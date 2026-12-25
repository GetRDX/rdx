//! The input-to-display probe of the `development` feature: the same measurement the Electron
//! viewer's `latency-probe-runner.ts` makes, in the core so that every platform's viewer has
//! one implementation (the standalone Direct session design, "Observability").
//!
//! A responder on the host flips a square of its screen between white and black when it
//! receives the probe's input. The probe presses, then watches the frames the presenter
//! decodes for the first one, delivered after the press, whose probe-rectangle luma crossed
//! the midpoint toward the new shade and that reached the display. The trial's answer is that
//! frame's timeline in milliseconds after t0, the moment the press was handed to the endpoint,
//! all on the viewer's clock (`rdx_viewer_now_us`); the host's times are on it too, by the
//! PING/PONG offset, and each carries the clock error bound. Only the luma of the rectangle
//! is the presenter's (`rdx_frame_sink::sample`).
//!
//! The probe is armed by `latency-probe-request.json` (`request`), writes
//! `latency-probe-<run_id>.jsonl` in the schema of the Electron viewer's probe journal, and
//! sends synthetic input: the key F13, or a click or a move at the request's points. It holds
//! no address, key or real input.

// The audio probe, armed by a request of its own beside this one's.
pub(crate) mod audio;

use crate::clock;
use crate::facade::SessionState;
use crate::journal::Journal;
use crate::ledger::{FrameRecord, Outcome};
use crate::observe::ArmedProbe;
use crate::request::{ProbeConfig, ProbeInput, Region, MOVE_OFFSET};
use crate::shared::Shared;
use rdx_input::{Button, KeyTransition, Point};
use serde_json::{json, Value};
use std::cell::Cell;
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// The key the probe presses: F13, which nothing else on a host uses.
const PROBE_KEY: u16 = 0x68;
/// How long the activation click is given to take the lease.
const ACTIVATION_SETTLE: Duration = Duration::from_millis(250);
/// How long a session may take to present before the probe gives up.
const PRESENT_WAIT: Duration = Duration::from_secs(20);
/// How long the first shade may take to settle, and each later one.
const INITIAL_STABLE_TIMEOUT: Duration = Duration::from_secs(10);
const STABLE_TIMEOUT: Duration = Duration::from_secs(5);
/// A shade counts when it stood this long.
const STABLE_FOR: Duration = Duration::from_millis(300);
/// Presses the lane did not send, in a row, before the run is called inactive.
const MAX_UNSENT: u32 = 5;
/// A presented frame slower than this from decoded to presented missed a 60 Hz composite.
const SLOW_PRESENT_US: i64 = 17_000;
const POLL: Duration = Duration::from_millis(2);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Tone {
    White,
    Black,
}

impl Tone {
    fn opposite(self) -> Self {
        match self {
            Self::White => Self::Black,
            Self::Black => Self::White,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::White => "white",
            Self::Black => "black",
        }
    }
}

/// A settled shade needs the whole square near one extreme, so encoder ramp-up frames count
/// as neither. The presenter reports one mean over the rectangle, which is its minimum and
/// maximum too.
pub(crate) fn settled(luma: f64) -> Option<Tone> {
    if luma >= 200.0 {
        Some(Tone::White)
    } else if luma <= 55.0 {
        Some(Tone::Black)
    } else {
        None
    }
}

/// The first visible change: the luma has passed the midpoint toward `expected`.
pub(crate) fn crossed(luma: f64, expected: Tone) -> bool {
    match expected {
        Tone::White => luma >= 128.0,
        Tone::Black => luma < 128.0,
    }
}

/// The rectangle to sample, as fractions of a decoded picture of `width` by `height`: the
/// probe square centred on the region, its side in thousandths of the width, clamped to the
/// picture.
pub(crate) fn sample_rect(region: Region, width: u32, height: u32) -> (f64, f64, f64, f64) {
    let (width, height) = (f64::from(width.max(1)), f64::from(height.max(1)));
    let side = (f64::from(region.size) / 1000.0 * width).round().max(2.0);
    let clamp = |start: f64, limit: f64| start.clamp(0.0, (limit - side).max(0.0));
    let x = clamp(
        (f64::from(region.x) / 1000.0 * width - side / 2.0).round(),
        width,
    );
    let y = clamp(
        (f64::from(region.y) / 1000.0 * height - side / 2.0).round(),
        height,
    );
    (
        x / width,
        y / height,
        (x + side) / width,
        (y + side) / height,
    )
}

fn ms(from_us: i64, t0_us: i64) -> Value {
    json!((from_us - t0_us) as f64 / 1000.0)
}

fn optional_ms(at_us: Option<i64>, t0_us: i64) -> Value {
    at_us.map_or(Value::Null, |at| ms(at, t0_us))
}

/// The frame that answered a press at `t0_us`: the first, by delivery, that was delivered
/// after it, reached the display, and whose luma crossed toward `expected`. A frame that
/// crossed and was skipped or failed never reached the glass; the frame that replaced it
/// carried its pixels and answers.
pub(crate) fn answering(
    frames: &[FrameRecord],
    t0_us: i64,
    expected: Tone,
) -> Option<&FrameRecord> {
    frames
        .iter()
        .filter(|frame| {
            frame.delivered_us >= t0_us
                && frame.outcome == Outcome::Presented
                && frame.luma.is_some_and(|luma| crossed(luma, expected))
        })
        .min_by_key(|frame| frame.delivered_us)
}

/// How many presented frames, delivered from `t0_us` to the answer (to the end of what was
/// watched, with no answer), the presenter gave no luma for. Each may have been the frame
/// that answered, in which case the answer came later than it should have.
pub(crate) fn without_luma(
    frames: &[FrameRecord],
    t0_us: i64,
    answer: Option<&FrameRecord>,
) -> u64 {
    let is_before_the_end = |frame: &&FrameRecord| {
        answer.is_none_or(|answer| frame.delivered_us <= answer.delivered_us)
    };
    frames
        .iter()
        .filter(|frame| {
            frame.delivered_us >= t0_us
                && frame.outcome == Outcome::Presented
                && frame.luma.is_none()
        })
        .filter(is_before_the_end)
        .count() as u64
}

/// The `direct_media` object of a trial (`docs/direct.md` section 11.5): the frame's timeline
/// in ms after t0, every stage the core does not stamp null, and the bound on the error of the
/// host's times. `None` when no frame answered.
pub(crate) fn timeline(answer: Option<&FrameRecord>, t0_us: i64) -> Value {
    let Some(frame) = answer else {
        return json!({
            "matched": "none", "frame_id": null, "key": null, "bytes": null, "capture_ms": null,
            "encoded_ms": null, "sent_first_ms": null, "sent_last_ms": null, "recv_first_ms": null,
            "recv_last_ms": null, "complete_ms": null, "decoded_ms": null, "render_ms": null,
            "drawable_ms": null, "gpu_done_ms": null, "present_ms": null, "glass_ms": null,
            "clock_error_ms": null,
        });
    };
    let host = |time: fn(&crate::ledger::HostTimes) -> i64| {
        optional_ms(frame.host.as_ref().map(time), t0_us)
    };
    json!({
        "matched": "luma",
        "frame_id": frame.frame_id,
        "key": frame.key,
        "bytes": frame.bytes,
        "capture_ms": host(|host| host.capture_us),
        "encoded_ms": host(|host| host.encoded_us),
        "sent_first_ms": host(|host| host.sent_first_us),
        "sent_last_ms": host(|host| host.sent_last_us),
        "recv_first_ms": ms(frame.recv_first_us, t0_us),
        "recv_last_ms": ms(frame.recv_last_us, t0_us),
        "complete_ms": ms(frame.complete_us, t0_us),
        "decoded_ms": optional_ms(frame.decoded_us, t0_us),
        // The presenter reports no present-path stamps through the frame interface.
        "render_ms": null,
        "drawable_ms": null,
        "gpu_done_ms": null,
        "present_ms": optional_ms(frame.presented_us, t0_us),
        "glass_ms": optional_ms(frame.glass_us, t0_us),
        "clock_error_ms": frame.host.map(|host| f64::from(host.clock_error_us) / 1000.0),
    })
}

/// Frames that were decoded and presented, and those of them slower than a 60 Hz composite
/// from decoded to presented: how loaded the viewer's compositor was. A covariate, never a
/// result.
pub(crate) fn present_load(frames: &[FrameRecord]) -> (u64, u64) {
    let times = |frame: &FrameRecord| Some((frame.decoded_us?, frame.presented_us?));
    let presented: Vec<_> = frames.iter().filter_map(times).collect();
    let slow = presented
        .iter()
        .filter(|(decoded, presented)| presented - decoded > SLOW_PRESENT_US)
        .count();
    (presented.len() as u64, slow as u64)
}

/// Why a run ended, as the Electron probe's `done` record names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Done {
    Completed,
    Cancelled,
    NoResponder,
    Inactive,
    NeverPresented,
}

impl Done {
    fn name(self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::Cancelled => "cancelled",
            Self::NoResponder => "no_responder",
            Self::Inactive => "inactive",
            Self::NeverPresented => "direct_media_never_presented",
        }
    }
}

/// Starts the probe on a thread of its own. It ends with the run, or with the session, and
/// the thread is done once its `done` record is written and its journal closed: the facade
/// holds the handle so that dropping the session can wait for that.
pub(crate) fn spawn(shared: Arc<Shared>, armed: ArmedProbe) -> Option<JoinHandle<()>> {
    std::thread::Builder::new()
        .name("rdx-viewer-probe".into())
        .spawn(move || {
            let ArmedProbe { request, journal } = armed;
            let mut runner = Runner {
                shared,
                config: request.config,
                journal,
                seed: u64::try_from(clock::now_us()).unwrap_or(1) | 1,
                trials: 0,
                is_cursor_beside: Cell::new(false),
            };
            let done = runner.drive();
            runner.report(
                "done",
                json!({"reason": done.name(), "trials": runner.trials}),
            );
            runner.journal.finish(if done == Done::Cancelled {
                "viewer_finished"
            } else {
                "done"
            });
        })
        .ok()
}

struct Runner {
    shared: Arc<Shared>,
    config: ProbeConfig,
    journal: Journal,
    seed: u64,
    trials: u32,
    /// Where the host's cursor rests: beside the activation point, or at it.
    is_cursor_beside: Cell<bool>,
}

impl Runner {
    fn report(&self, kind: &'static str, fields: Value) {
        self.journal.record(kind, fields);
    }

    fn is_live(&self) -> bool {
        !self.shared.is_closing()
            && !matches!(
                self.shared.state(),
                SessionState::Failed { .. } | SessionState::Ended { .. }
            )
    }

    /// Sleeps `duration`, polling the presenter for lumas. False when the session ended.
    fn pause(&self, duration: Duration) -> bool {
        let until = Instant::now() + duration;
        while self.is_live() {
            self.sample_new_frames();
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return true;
            }
            self.shared.dev.ledger.wait(left.min(POLL));
        }
        false
    }

    /// Asks the presenter for the luma of each frame it decoded since the last time.
    fn sample_new_frames(&self) {
        let ledger = &self.shared.dev.ledger;
        while let Some((attempt, frame_id)) = ledger.to_sample() {
            let picture = self.shared.frames.picture();
            let rect = sample_rect(self.config.region, picture.width, picture.height);
            if let Some(luma) = self.shared.frames.sample(attempt, frame_id, rect) {
                ledger.set_luma(attempt, frame_id, luma);
            }
        }
    }

    fn random_gap(&mut self) -> Duration {
        // xorshift: the gaps only need to be unequal, not unpredictable.
        self.seed ^= self.seed << 13;
        self.seed ^= self.seed >> 7;
        self.seed ^= self.seed << 17;
        let span = u64::from(self.config.gap_max_ms - self.config.gap_min_ms) + 1;
        Duration::from_millis(u64::from(self.config.gap_min_ms) + self.seed % span)
    }

    fn drive(&mut self) -> Done {
        match self.arm() {
            Ok(current) => self.run_trials(current),
            Err(done) => done,
        }
    }

    /// Waits for the session to present, finds the shade the responder starts in and reports
    /// the probe armed.
    fn arm(&self) -> Result<Tone, Done> {
        if let Some(done) = self.wait_presenting() {
            return Err(done);
        }
        if !self.activate() {
            return Err(Done::Cancelled);
        }
        let initial = self
            .stable_shade(INITIAL_STABLE_TIMEOUT)
            .ok_or_else(|| self.not_stable())?;
        let picture = self.shared.frames.picture();
        // The view the shell reported; before it reported one, the picture's own size.
        let (surface_width, surface_height) = self
            .shared
            .viewport()
            .wanted_size()
            .map(|(width, height)| (u32::from(width), u32::from(height)))
            .unwrap_or((picture.width, picture.height));
        self.report(
            "armed",
            json!({
                "video_width": picture.width,
                "video_height": picture.height,
                "initial": initial.name(),
                "surface_width": surface_width,
                "surface_height": surface_height,
                // The core knows the view in device pixels already.
                "device_pixel_ratio": 1,
                "native_presenter": "direct_media",
            }),
        );
        if !self.pause(Duration::from_millis(u64::from(self.config.settle_ms))) {
            return Err(Done::Cancelled);
        }
        Ok(initial)
    }

    fn run_trials(&mut self, mut current: Tone) -> Done {
        let mut unsent = 0;
        for index in 1..=self.config.trials {
            let gap = self.random_gap();
            if !self.pause(gap) {
                return Done::Cancelled;
            }
            let outcome = self.trial(index, current.opposite(), gap);
            self.trials = index;
            if let Some(done) = self.after_trial(outcome, &mut unsent) {
                return done;
            }
            match self.stable_shade(STABLE_TIMEOUT) {
                Some(observed) => current = observed,
                None => return self.not_stable(),
            }
        }
        Done::Completed
    }

    /// What a trial's outcome asks of the run: it ends when the session did or the lane
    /// sent nothing five times running, and the lease is taken again where input was lost.
    fn after_trial(&self, outcome: &str, unsent: &mut u32) -> Option<Done> {
        if !self.is_live() {
            return Some(Done::Cancelled);
        }
        *unsent = if outcome == "not_sent" {
            *unsent + 1
        } else {
            0
        };
        if *unsent >= MAX_UNSENT {
            return Some(Done::Inactive);
        }
        // A move that timed out may have been dropped silently, and only a click takes the
        // lease again.
        let needs_activation = outcome == "not_sent"
            || (self.config.input == ProbeInput::Move && outcome == "timeout");
        (needs_activation && !self.activate()).then_some(Done::Cancelled)
    }

    fn not_stable(&self) -> Done {
        if self.is_live() {
            Done::NoResponder
        } else {
            Done::Cancelled
        }
    }

    /// Waits until the session presents with its input lane ready.
    fn wait_presenting(&self) -> Option<Done> {
        let until = Instant::now() + PRESENT_WAIT;
        loop {
            if !self.is_live() {
                return Some(Done::Cancelled);
            }
            let picture = self.shared.frames.picture();
            let is_ready = self.shared.state() == SessionState::Presenting
                && self.shared.is_input_ready()
                && picture.width != 0;
            if is_ready {
                return None;
            }
            if Instant::now() >= until {
                return Some(Done::NeverPresented);
            }
            self.shared.dev.ledger.wait(Duration::from_millis(20));
        }
    }

    /// Waits until the rectangle shows one settled shade for [`STABLE_FOR`].
    fn stable_shade(&self, timeout: Duration) -> Option<Tone> {
        let until = Instant::now() + timeout;
        let mut current: Option<(Tone, Instant)> = None;
        while self.is_live() && Instant::now() < until {
            self.sample_new_frames();
            let observed = self
                .shared
                .dev
                .ledger
                .latest_luma()
                .and_then(|(luma, ..)| settled(luma));
            match (observed, current) {
                (None, _) => current = None,
                (Some(tone), Some((held, since))) if tone == held => {
                    if since.elapsed() >= STABLE_FOR {
                        return Some(tone);
                    }
                }
                (Some(tone), _) => current = Some((tone, Instant::now())),
            }
            self.shared.dev.ledger.wait(POLL);
        }
        None
    }

    /// One press at the activation point, taking the input lease, until the lane sent it.
    fn activate(&self) -> bool {
        let until = Instant::now() + PRESENT_WAIT;
        while self.is_live() && Instant::now() < until {
            if self.press_click().is_some() {
                return self.pause(ACTIVATION_SETTLE);
            }
            if !self.pause(Duration::from_millis(50)) {
                return false;
            }
        }
        false
    }

    fn point(&self, (x, y): (u16, u16)) -> Point {
        let scale = |thousandths: u16| (u32::from(thousandths) * 65_535 / 1000) as u16;
        Point {
            x: scale(x),
            y: scale(y),
        }
    }

    /// Presses and releases the primary button at the activation point. When the packet was
    /// handed to the endpoint: t0. The stamp is cleared and read in the one hold of the input
    /// lock that sends the press, so no heartbeat of the session's thread can set it.
    fn press_click(&self) -> Option<i64> {
        let at = self.point(self.config.click);
        // The click moves the host's cursor to the activation point.
        self.is_cursor_beside.set(false);
        self.shared.input_stamped(|lane, now, send| {
            lane.button(Button::Primary, true, at, now, send);
            lane.button(Button::Primary, false, at, now, send);
        })
    }

    /// The trial's input. When its first packet was handed to the endpoint: t0.
    fn press(&self) -> Option<i64> {
        match self.config.input {
            ProbeInput::Click => self.press_click(),
            ProbeInput::Key => self.shared.input_stamped(|lane, now, send| {
                for transition in [KeyTransition::Down, KeyTransition::Up] {
                    lane.key(PROBE_KEY, transition, false, now, send);
                }
            }),
            ProbeInput::Move => {
                // A move goes to wherever the cursor is not: the point beside the activation
                // point, or back to it.
                let (x, y) = self.config.click;
                let beside = (x + MOVE_OFFSET).min(1000);
                let was_beside = self.is_cursor_beside.replace(!self.is_cursor_beside.get());
                let at = self.point(if was_beside { (x, y) } else { (beside, y) });
                self.shared
                    .input_stamped(|lane, now, send| lane.pointer(at, now, send))
            }
        }
    }

    /// One trial: press, then watch for the frame that answers. Reports it and returns its
    /// outcome.
    fn trial(&self, index: u32, expected: Tone, gap: Duration) -> &'static str {
        let ledger = &self.shared.dev.ledger;
        let mark = ledger.mark();
        // The frames just before the press count toward the trial's present load.
        let mut earlier = ledger.since(mark.saturating_sub(8));
        earlier.retain(|frame| frame.sequence <= mark);
        let pressed_at = clock::now_us();
        let sent = self.press();
        let t0 = sent.unwrap_or(pressed_at);
        let (frames, answer) = match sent {
            Some(_) => self.watch(mark, t0, expected),
            None => (Vec::new(), None),
        };
        let outcome = match (sent, &answer) {
            (None, _) => "not_sent",
            (Some(_), Some(_)) => "ok",
            (Some(_), None) => "timeout",
        };
        let (presented, slow) = present_load(&[earlier, frames.clone()].concat());
        let unsampled = without_luma(&frames, t0, answer.as_ref());
        self.report(
            "trial",
            json!({
                "index": index,
                "input": self.config.input.name(),
                "outcome": outcome,
                "expected": expected.name(),
                "gap_ms": gap.as_millis() as u64,
                "first": null,
                "settled": null,
                "frames": frames.len(),
                "readback_ms_max": 0,
                // The core does not see the window: it reports what a headless run would.
                "visible": true,
                "focused": true,
                "stats": null,
                "native": null,
                "direct_media": timeline(answer.as_ref(), t0),
                "dm_frames_presented": presented,
                "dm_frames_slow_present": slow,
                // Optional: the Electron probe's trials carry none.
                "dm_frames_no_luma": unsampled,
            }),
        );
        outcome
    }

    /// Watches the frames delivered after `mark` for the one that answers a press at `t0`,
    /// until it comes or the trial's time is up. The frames seen, and the answer.
    fn watch(&self, mark: u64, t0: i64, expected: Tone) -> (Vec<FrameRecord>, Option<FrameRecord>) {
        let ledger = &self.shared.dev.ledger;
        let until = Instant::now() + Duration::from_millis(u64::from(self.config.timeout_ms));
        let mut frames = Vec::new();
        while self.is_live() && Instant::now() < until {
            self.sample_new_frames();
            frames = ledger.since(mark);
            if let Some(answer) = answering(&frames, t0, expected) {
                let answer = answer.clone();
                return (frames, Some(answer));
            }
            ledger.wait(POLL);
        }
        (frames, None)
    }
}

#[cfg(test)]
mod tests;
