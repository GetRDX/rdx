//! What a session did on its video path, counted while it runs and said once when it ends
//! (docs/guest-latency.md, "What a session reports"). Plain counts and times only: nothing of
//! the guest, the link or the host, since the line goes to a host's log.

use std::{
    fmt,
    time::{Duration, Instant},
};

use rdx_guest::{
    datagram::{Fallback, HostCounts},
    Buttons, PaceCutReason,
};

use super::{
    pace::{Pace, Room},
    sizer::Sizer,
};
use crate::route::RelayRoute;

/// The most samples a distribution keeps. Past it every other sample is dropped and only every
/// second (then fourth, ...) new one is kept, so a long session stays bounded.
const MOST_KEPT: usize = 2048;
pub(super) const MEDIAN: usize = 50;
const NINETIETH: usize = 90;
const WAITS: usize = 8;
/// The line's key of each reason a wanted frame waited, in [`Wait`]'s order.
const WAIT_KEYS: [&str; WAITS] = [
    "wait_pace",
    "wait_encoder",
    "wait_outbox",
    "wait_stalled",
    "wait_bytes",
    "wait_most",
    "wait_queue",
    "wait_window",
];

/// What one guest session did on its video path, handed to its desktop when it ends
/// ([`SharedDesktop::summary`](super::SharedDesktop::summary)). Its [`Display`](fmt::Display) is one
/// line of `key=value` fields that starts `guest_session `.
#[derive(Debug, Clone, PartialEq)]
pub struct SessionSummary {
    /// From the first frame handed to the writer to the session's end; 0 with no frame.
    pub seconds: f32,
    pub frames: u64,
    /// Video key frames.
    pub keys: u64,
    /// Frames sent as JPEG.
    pub jpeg: u64,
    /// Video frames the encoder made too large for the wire, which were not sent.
    pub oversized: u64,
    /// Frames whose size differs from the frame before.
    pub resizes: u64,
    /// The payload bytes of the frames sent.
    pub bytes: u64,
    /// The rate the pace asked for at the first frame, its least and greatest, and at the end.
    pub rate_kbps: [u32; 4],
    /// Times the rate was lowered for a high queue.
    pub cuts: u64,
    /// Times a high queue would have lowered the rate but the session's own load could not be its
    /// cause, so the rate was kept: at most once each hold a cut observes, as often as cuts could
    /// have come.
    pub withheld: u64,
    /// Lowering steps taken while frames went unshown past their allowance.
    pub stall_cuts: u64,
    /// Times the rate rose; a judgement at the bound, which leaves the rate where it is, is not one.
    pub raises: u64,
    /// Times the pace stalled.
    pub stalls: u64,
    /// Automatic's ceiling on the rate in force at the end, in kbit/s; 0 when none was, in Manual
    /// or before a first frame told the screen's size.
    pub ceiling_kbps: u32,
    /// The round trips the pace measured: least, median, 90th percentile, greatest.
    pub rtt_ms: [u32; 4],
    /// The greatest the pace's moving mean queue reached.
    pub queue_ms_max: u32,
    /// From asking the desktop for a picture to its frame: median, 90th percentile, greatest.
    pub shot_ms: [u32; 3],
    /// From a frame's messages entering the outbox to all of them being with the writer: median,
    /// 90th percentile, greatest.
    pub drain_ms: [u32; 3],
    /// From a video frame's submission to the encoder to its frame, key frames and frames of an
    /// unchanged picture too: median, 90th percentile, greatest.
    pub encode_ms: [u32; 3],
    /// Times Automatic's sizer cut the picture's size for an encoder that overran the frame
    /// budget, and raised it again for one with headroom.
    pub size_cuts: u64,
    pub size_raises: u64,
    /// The sizer's cap on the picture's long edge, in thousandths of the screen's: the least it
    /// reached, and at the end.
    pub size_cap: [u16; 2],
    /// Video frames of a picture new to the guest whose capture time the desktop's source said.
    pub aged: u64,
    /// For those frames, the time from the desktop having the captured frame to the encode being
    /// submitted, in microseconds: least, median, 90th percentile, greatest.
    pub age_ask_us: [u32; 4],
    /// For the same frames, the time from the desktop having the captured frame to all of the
    /// frame's messages being with the writer, in microseconds: least, median, 90th percentile,
    /// greatest.
    pub age_sent_us: [u32; 4],
    /// Each `(count, total ms)` of a wanted frame not yet asked for: too early for the frame rate.
    pub wait_pace: (u64, u64),
    /// The picture before is still asked for.
    pub wait_encoder: (u64, u64),
    /// The frame before is not all with the writer yet, or a quality word waits.
    pub wait_outbox: (u64, u64),
    /// The pace is stalled.
    pub wait_stalled: (u64, u64),
    /// The unshown bytes fill the byte window.
    pub wait_bytes: (u64, u64),
    /// The most frames a session may have unshown, fifteen, are unshown.
    pub wait_most: (u64, u64),
    /// Three or more frames are unshown, the queue is high, and the unshown bytes fill what the
    /// path holds (or that is not measured yet).
    pub wait_queue: (u64, u64),
    /// The unshown bytes fill the window, or there is no window yet.
    pub wait_window: (u64, u64),
    /// The guest's movements taken (tag 18), and of those, the ones added into a movement that
    /// waited for the desktop.
    pub motions: u64,
    pub summed: u64,
    /// The guest's wheel messages taken (tag 19).
    pub wheels: u64,
    /// Presses of the primary, secondary and middle buttons the session handed on, each a
    /// button that went down from one set handed on to the next; the older pointer's included.
    pub presses: [u64; 3],
    /// The datagram lane (§14 of `docs/superpowers/specs/2026-11-18-guest-datagram-lane-design.md`):
    /// `webrtc`, `udp`, `wt` once an attempt was answered, else `none`.
    pub dg_carrier: &'static str,
    /// The last answered attempt's datagram size, 0 for none.
    pub dg_size: u16,
    /// Time with video on datagrams.
    pub dg_seconds: f32,
    /// HELLOs answered, accepted or refused.
    pub dg_attempts: u64,
    /// Ended attempts by reason, in §3.6's order: quiet, page_quiet, storm, carrier, forged,
    /// damaged, probe, host.
    pub dg_fallbacks: [u64; 8],
    /// Refusals other than `early`.
    pub dg_refused: u64,
    /// RECOVERs applied, and the key frames they caused.
    pub dg_recovers: u64,
    pub dg_recover_keys: u64,
    /// From the last FEEDBACK applied.
    pub dg_loss_events: u32,
    /// Sealed datagram bytes handed to the lane, and the parity shards' share of them.
    pub dg_bytes: u64,
    pub dg_parity_bytes: u64,
    /// Packets dropped before AEAD, failures to open, sound too large to send.
    pub dg_dropped: u64,
    /// The least pace_bps any attempt of the session reached, 0 for none.
    pub dg_pace_least_kbps: u32,
    /// The route of the pipe the session ran on (§8.7 of
    /// `docs/superpowers/specs/2026-11-23-guest-route-handout-design.md`); a Web Connect session
    /// runs proxied.
    pub route: RelayRoute,
}

/// What the session's datagram lane did, for its summary: counts and times only.
#[derive(Debug, Default, Clone)]
pub(super) struct DatagramTally {
    pub(super) carrier: Option<&'static str>,
    pub(super) size: u16,
    /// Since when video is on datagrams, while it is.
    pub(super) on_since: Option<Instant>,
    on_total: Duration,
    pub(super) attempts: u64,
    fallbacks: [u64; 8],
    pub(super) refused: u64,
    pub(super) loss_events: u32,
    counts: HostCounts,
    pace_least_bps: Option<u64>,
}

impl DatagramTally {
    /// An attempt ended for `reason`, with these counts.
    pub(super) fn ended(&mut self, reason: Fallback, counts: HostCounts) {
        if let Some(count) = self.fallbacks.get_mut(usize::from(reason as u8) - 1) {
            *count += 1;
        }
        self.add(counts);
    }

    pub(super) fn add(&mut self, counts: HostCounts) {
        self.counts.bytes += counts.bytes;
        self.counts.parity_bytes += counts.parity_bytes;
        self.counts.dropped += counts.dropped;
        self.counts.recovers += counts.recovers;
        self.counts.recover_keys += counts.recover_keys;
    }

    /// Video left datagrams at `now`, if it was on them.
    pub(super) fn off_datagrams(&mut self, now: Instant) {
        if let Some(since) = self.on_since.take() {
            self.on_total += now.saturating_duration_since(since);
        }
    }

    pub(super) fn pace_least(&mut self, bps: u64) {
        self.pace_least_bps = Some(self.pace_least_bps.map_or(bps, |least| least.min(bps)));
    }
}

impl SessionSummary {
    fn waits(&self) -> [(u64, u64); WAITS] {
        [
            self.wait_pace,
            self.wait_encoder,
            self.wait_outbox,
            self.wait_stalled,
            self.wait_bytes,
            self.wait_most,
            self.wait_queue,
            self.wait_window,
        ]
    }
}

impl fmt::Display for SessionSummary {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let [first, least, greatest, last] = self.rate_kbps;
        let [rtt_min, rtt_p50, rtt_p90, rtt_max] = self.rtt_ms;
        let [shot_p50, shot_p90, shot_max] = self.shot_ms;
        let [drain_p50, drain_p90, drain_max] = self.drain_ms;
        let [encode_p50, encode_p90, encode_max] = self.encode_ms;
        let [cap_least, cap_last] = self.size_cap;
        let [ask_min, ask_p50, ask_p90, ask_max] = self.age_ask_us;
        let [sent_min, sent_p50, sent_p90, sent_max] = self.age_sent_us;
        write!(
            f,
            "guest_session seconds={:.1} frames={} keys={} jpeg={} oversized={} resizes={} bytes={}",
            self.seconds, self.frames, self.keys, self.jpeg, self.oversized, self.resizes, self.bytes
        )?;
        write!(
            f,
            " rate_kbps={first}/{least}/{greatest}/{last} cuts={} withheld={} stall_cuts={} \
             raises={} stalls={} ceiling_kbps={}",
            self.cuts, self.withheld, self.stall_cuts, self.raises, self.stalls, self.ceiling_kbps
        )?;
        write!(
            f,
            " rtt_ms={rtt_min}/{rtt_p50}/{rtt_p90}/{rtt_max} queue_ms_max={}",
            self.queue_ms_max
        )?;
        write!(
            f,
            " shot_ms={shot_p50}/{shot_p90}/{shot_max} drain_ms={drain_p50}/{drain_p90}/{drain_max} \
             encode_ms={encode_p50}/{encode_p90}/{encode_max} size_cuts={} size_raises={} \
             size_cap={cap_least}/{cap_last} aged={} \
             age_ask_us={ask_min}/{ask_p50}/{ask_p90}/{ask_max} \
             age_sent_us={sent_min}/{sent_p50}/{sent_p90}/{sent_max}",
            self.size_cuts, self.size_raises, self.aged
        )?;
        for (key, (count, ms)) in WAIT_KEYS.iter().zip(self.waits()) {
            write!(f, " {key}={count}:{ms}")?;
        }
        let [quiet, page_quiet, storm, carrier, forged, damaged, probe, host] = self.dg_fallbacks;
        write!(
            f,
            " dg_carrier={} dg_size={} dg_seconds={:.1} dg_attempts={} \
             dg_fallbacks={quiet}/{page_quiet}/{storm}/{carrier}/{forged}/{damaged}/{probe}/{host} \
             dg_refused={} dg_recovers={} dg_recover_keys={} dg_loss_events={} dg_bytes={} \
             dg_parity_bytes={} dg_dropped={} dg_pace_least_kbps={}",
            self.dg_carrier,
            self.dg_size,
            self.dg_seconds,
            self.dg_attempts,
            self.dg_refused,
            self.dg_recovers,
            self.dg_recover_keys,
            self.dg_loss_events,
            self.dg_bytes,
            self.dg_parity_bytes,
            self.dg_dropped,
            self.dg_pace_least_kbps
        )?;
        // The pointer's fields come last but for the route, which is appended after them.
        let [primary, secondary, middle] = self.presses;
        write!(
            f,
            " motions={} summed={} wheels={} presses={primary}/{secondary}/{middle}",
            self.motions, self.summed, self.wheels
        )?;
        write!(f, " route={}", self.route.as_str())
    }
}

/// A bounded set of samples of one time ([`MOST_KEPT`]).
#[derive(Debug)]
pub(super) struct Kept {
    samples: Vec<Duration>,
    /// Every `stride`th sample is kept, counted from the first.
    stride: u64,
    seen: u64,
}

impl Default for Kept {
    fn default() -> Self {
        Self {
            samples: Vec::new(),
            stride: 1,
            seen: 0,
        }
    }
}

impl Kept {
    pub(super) fn push(&mut self, sample: Duration) {
        let index = self.seen;
        self.seen += 1;
        if !index.is_multiple_of(self.stride) {
            return;
        }
        if self.samples.len() >= MOST_KEPT {
            self.thin();
            if !index.is_multiple_of(self.stride) {
                return;
            }
        }
        self.samples.push(sample);
    }

    /// Drops every other sample kept, and keeps half as many new ones from here on.
    fn thin(&mut self) {
        let mut position = 0usize;
        self.samples.retain(|_| {
            position += 1;
            !position.is_multiple_of(2)
        });
        self.stride *= 2;
    }

    /// The least, median, 90th percentile and greatest of what is kept, nearest-rank; zeros when
    /// nothing is.
    fn spread(&self) -> [Duration; 4] {
        let mut sorted = self.samples.clone();
        sorted.sort_unstable();
        let least = sorted.first().copied().unwrap_or_default();
        let greatest = sorted.last().copied().unwrap_or_default();
        [
            least,
            nearest_rank(&sorted, MEDIAN),
            nearest_rank(&sorted, NINETIETH),
            greatest,
        ]
    }

    /// [`spread`](Self::spread) in milliseconds.
    fn spread_ms(&self) -> [u32; 4] {
        self.spread().map(ms)
    }

    /// [`spread`](Self::spread) in microseconds, for times too short to say in milliseconds.
    fn spread_us(&self) -> [u32; 4] {
        self.spread().map(us)
    }

    /// The median, 90th percentile and greatest, in milliseconds.
    pub(super) fn upper_ms(&self) -> [u32; 3] {
        let [_, median, ninetieth, greatest] = self.spread_ms();
        [median, ninetieth, greatest]
    }
}

pub(super) fn nearest_rank(sorted: &[Duration], percent: usize) -> Duration {
    let rank = (sorted.len() * percent).div_ceil(100).max(1);
    sorted.get(rank - 1).copied().unwrap_or_default()
}

fn ms(duration: Duration) -> u32 {
    u32::try_from(duration.as_millis()).unwrap_or(u32::MAX)
}

fn us(duration: Duration) -> u32 {
    u32::try_from(duration.as_micros()).unwrap_or(u32::MAX)
}

fn total_ms(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

/// What the pace did to its rate and saw of the path, which it counts as it goes.
#[derive(Debug)]
pub(super) struct Counted {
    cuts: u64,
    loss_cuts: u64,
    withheld: u64,
    stall_cuts: u64,
    raises: u64,
    stalls: u64,
    oversized: u64,
    last_cut_reason: PaceCutReason,
    least_rate: u32,
    greatest_rate: u32,
    round_trips: Kept,
    /// The greatest mean queue, in nanoseconds.
    queue_max: i128,
}

impl Counted {
    pub(super) fn new(rate: u32) -> Self {
        Self {
            cuts: 0,
            loss_cuts: 0,
            withheld: 0,
            stall_cuts: 0,
            raises: 0,
            stalls: 0,
            oversized: 0,
            last_cut_reason: PaceCutReason::None,
            least_rate: rate,
            greatest_rate: rate,
            round_trips: Kept::default(),
            queue_max: 0,
        }
    }

    fn rate(&mut self, rate: u32) {
        self.least_rate = self.least_rate.min(rate);
        self.greatest_rate = self.greatest_rate.max(rate);
    }

    /// The rate was lowered to `rate` for a high queue.
    pub(super) fn cut(&mut self, rate: u32) {
        self.cuts += 1;
        self.last_cut_reason = PaceCutReason::Queue;
        self.rate(rate);
    }

    /// The rate was lowered to `rate` for datagram loss.
    pub(super) fn loss_cut(&mut self, rate: u32) {
        self.loss_cuts += 1;
        self.last_cut_reason = PaceCutReason::Loss;
        self.rate(rate);
    }

    /// A high queue would have lowered the rate, but the session's load could not be its cause.
    pub(super) fn withheld(&mut self) {
        self.withheld += 1;
    }

    /// The encoder made a frame too large for the wire; the rate is `rate` after it.
    pub(super) fn oversized(&mut self, rate: u32) {
        self.oversized += 1;
        self.last_cut_reason = PaceCutReason::Oversized;
        self.rate(rate);
    }

    /// The rate was lowered `steps` times, to `rate`, while frames went unshown too long.
    pub(super) fn stall_cut(&mut self, steps: u64, rate: u32) {
        self.stall_cuts += steps;
        self.last_cut_reason = PaceCutReason::Stall;
        self.rate(rate);
    }

    /// Cold-start rate adapted down to proven narrow throughput.
    pub(super) fn startup_cut(&mut self, rate: u32) {
        self.last_cut_reason = PaceCutReason::Startup;
        self.rate(rate);
    }

    /// Rate clamped down by a cap (`CarryCap` or user/ceiling `Cap`).
    pub(super) fn cap_cut(&mut self, reason: PaceCutReason, rate: u32) {
        self.last_cut_reason = reason;
        self.rate(rate);
    }

    /// Clears the last cut reason (e.g. after a Manual lift).
    pub(super) fn clear_cut_reason(&mut self) {
        self.last_cut_reason = PaceCutReason::None;
    }

    /// The rate rose to `rate`.
    pub(super) fn raised(&mut self, rate: u32) {
        self.raises += 1;
        self.rate(rate);
    }

    /// The guest's own bound on the rate held it to `rate`.
    pub(super) fn limited(&mut self, rate: u32) {
        self.rate(rate);
    }

    pub(super) fn cuts(&self) -> u64 {
        self.cuts
    }

    pub(super) fn loss_cuts(&self) -> u64 {
        self.loss_cuts
    }

    pub(super) fn stall_cuts(&self) -> u64 {
        self.stall_cuts
    }

    pub(super) fn raises(&self) -> u64 {
        self.raises
    }

    pub(super) fn last_cut_reason(&self) -> PaceCutReason {
        self.last_cut_reason
    }

    pub(super) fn stalled(&mut self) {
        self.stalls += 1;
    }

    pub(super) fn round_trip(&mut self, round_trip: Duration) {
        self.round_trips.push(round_trip);
    }

    pub(super) fn queue(&mut self, nanos: i128) {
        self.queue_max = self.queue_max.max(nanos);
    }

    fn queue_max_ms(&self) -> u32 {
        let nanos = u64::try_from(self.queue_max).unwrap_or_default();
        ms(Duration::from_nanos(nanos))
    }
}

/// Why a frame a session wanted was not asked for, in the order the session judges them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Wait {
    Pace,
    Encoder,
    Outbox,
    Stalled,
    Bytes,
    Most,
    Queue,
    Window,
}

impl Wait {
    fn index(self) -> usize {
        self as usize
    }

    /// Whether real delivery backpressure held the frame: the frame before is not all with the
    /// writer, the pace is stalled, or unshown bytes filled the byte window. Excludes
    /// `Wait::Queue` and app-limited `Wait::Window`/`Wait::Most` so RTT jitter cannot feed a
    /// circular `Load::can_be_cause()` cut spiral.
    pub(super) fn is_path(self) -> bool {
        matches!(self, Self::Outbox | Self::Stalled | Self::Bytes)
    }
}

/// What held a wanted frame this turn: the picture before still asked for, then the frame before
/// not all with the writer, then the pace's own rule, then the frame rate. `None` when none did.
pub(super) fn held_by(
    is_asking: bool,
    is_outbox_busy: bool,
    room: Room,
    is_early: bool,
) -> Option<Wait> {
    let pace = match room {
        Room::Yes => None,
        Room::Stalled => Some(Wait::Stalled),
        Room::Bytes => Some(Wait::Bytes),
        Room::Most => Some(Wait::Most),
        Room::Queue => Some(Wait::Queue),
        Room::Window => Some(Wait::Window),
        // The datagram ledger's hold is counted with the stream's stall: both hold what the session
        // would ask on its own until the frames before are answered.
        Room::Held => Some(Wait::Stalled),
    };
    if is_asking {
        Some(Wait::Encoder)
    } else if is_outbox_busy {
        Some(Wait::Outbox)
    } else {
        pace.or(is_early.then_some(Wait::Pace))
    }
}

/// When the desktop had the frame a picture was encoded from, and when its encode was submitted,
/// on one monotonic clock.
#[derive(Debug, Clone, Copy)]
pub(super) struct Aged {
    pub(super) captured: Instant,
    pub(super) submitted: Instant,
}

/// What a frame the session sent was, and when its picture was asked for.
pub(super) struct Sent {
    pub(super) asked_at: Instant,
    /// The picture's capture and the encode's submission, when the frame's picture was new to the
    /// guest and the source said when it had it.
    pub(super) aged: Option<Aged>,
    pub(super) size: (u16, u16),
    pub(super) payload_bytes: u32,
    pub(super) is_video: bool,
    pub(super) is_key: bool,
}

#[derive(Debug, Default, Clone, Copy)]
struct Waited {
    count: u64,
    total: Duration,
}

/// The session's own count of its frames and of what held them, kept by its loop.
#[derive(Debug, Default)]
pub(super) struct Tally {
    first_at: Option<Instant>,
    frames: u64,
    keys: u64,
    jpeg: u64,
    resizes: u64,
    bytes: u64,
    size: Option<(u16, u16)>,
    first_rate: u32,
    shots: Kept,
    drains: Kept,
    /// How many frames were aged, and the ages at the ask and when sent.
    aged: u64,
    age_asks: Kept,
    age_sents: Kept,
    /// When the messages of each frame not yet all with the writer entered the outbox, and when
    /// its picture was captured if it was aged.
    draining: Vec<(Instant, Option<Instant>)>,
    waits: [Waited; WAITS],
    /// The reason the last turn recorded, and when.
    waiting: Option<(Wait, Instant)>,
    motions: u64,
    summed: u64,
    wheels: u64,
    presses: [u64; 3],
    datagrams: DatagramTally,
}

impl Tally {
    /// What the session's datagram lane did, said with the rest when it ends.
    pub(super) fn datagrams(&mut self, datagrams: DatagramTally) {
        self.datagrams = datagrams;
    }

    /// A frame's messages entered the outbox at `now`; the pace asked for `rate_bps` then.
    pub(super) fn frame_sent(&mut self, sent: Sent, rate_bps: u32, now: Instant) {
        if self.first_at.is_none() {
            self.first_at = Some(now);
            self.first_rate = rate_bps;
        }
        self.frames += 1;
        self.keys += u64::from(sent.is_key);
        self.jpeg += u64::from(!sent.is_video);
        self.resizes += u64::from(self.size.is_some_and(|size| size != sent.size));
        self.size = Some(sent.size);
        self.bytes += u64::from(sent.payload_bytes);
        self.shots
            .push(now.saturating_duration_since(sent.asked_at));
        if let Some(aged) = sent.aged {
            self.aged += 1;
            self.age_asks
                .push(aged.submitted.saturating_duration_since(aged.captured));
        }
        self.draining
            .push((now, sent.aged.map(|aged| aged.captured)));
    }

    /// The outbox's frames are all with the writer as of `now`.
    pub(super) fn outbox_drained(&mut self, now: Instant) {
        for (entered, captured) in self.draining.drain(..) {
            self.drains.push(now.saturating_duration_since(entered));
            if let Some(captured) = captured {
                self.age_sents.push(now.saturating_duration_since(captured));
            }
        }
    }

    /// One turn of the session's loop at `now`, and what held a wanted frame in it, if one was
    /// wanted and not asked for. The time since the last turn goes to the reason it recorded.
    pub(super) fn turn(&mut self, now: Instant, held: Option<Wait>) {
        if let Some((reason, since)) = self.waiting {
            self.waits[reason.index()].total += now.saturating_duration_since(since);
        }
        let previous = self.waiting.map(|(reason, _)| reason);
        if let Some(reason) = held.filter(|reason| previous != Some(*reason)) {
            self.waits[reason.index()].count += 1;
        }
        self.waiting = held.map(|reason| (reason, now));
    }

    /// The session took a movement from its guest, and added it into one that waited for the
    /// desktop when `summed`.
    pub(super) fn motion_taken(&mut self, summed: bool) {
        self.motions += 1;
        self.summed += u64::from(summed);
    }

    /// The session took a wheel message from its guest.
    pub(super) fn wheel_taken(&mut self) {
        self.wheels += 1;
    }

    /// The session handed on `now` after `before`: each button down in it and up before is a
    /// press.
    pub(super) fn pressed(&mut self, before: Buttons, now: Buttons) {
        let buttons = [Buttons::PRIMARY, Buttons::SECONDARY, Buttons::MIDDLE];
        for (presses, button) in self.presses.iter_mut().zip(buttons) {
            *presses += u64::from(now.contains(button) && !before.contains(button));
        }
    }

    /// The summary of a session that ended at `end`, its pace and sizer as they ended.
    pub(super) fn summary(&mut self, pace: &Pace, sizer: &Sizer, end: Instant) -> SessionSummary {
        self.turn(end, None);
        let counted = pace.counted();
        let seconds = self.first_at.map_or(0.0, |first| {
            end.saturating_duration_since(first).as_secs_f32()
        });
        let wait = |reason: Wait| {
            let waited = self.waits[reason.index()];
            (waited.count, total_ms(waited.total))
        };
        SessionSummary {
            seconds,
            frames: self.frames,
            keys: self.keys,
            jpeg: self.jpeg,
            oversized: counted.oversized,
            resizes: self.resizes,
            bytes: self.bytes,
            rate_kbps: [
                self.first_rate,
                counted.least_rate,
                counted.greatest_rate,
                pace.rate().bits_per_second,
            ]
            .map(|bits| bits / 1000),
            cuts: counted.cuts,
            withheld: counted.withheld,
            stall_cuts: counted.stall_cuts,
            raises: counted.raises,
            stalls: counted.stalls,
            ceiling_kbps: pace.ceiling().map_or(0, |bits| bits / 1000),
            rtt_ms: counted.round_trips.spread_ms(),
            queue_ms_max: counted.queue_max_ms(),
            shot_ms: self.shots.upper_ms(),
            drain_ms: self.drains.upper_ms(),
            encode_ms: sizer.encode_ms(),
            size_cuts: sizer.cuts(),
            size_raises: sizer.raises(),
            size_cap: sizer.caps(),
            aged: self.aged,
            age_ask_us: self.age_asks.spread_us(),
            age_sent_us: self.age_sents.spread_us(),
            wait_pace: wait(Wait::Pace),
            wait_encoder: wait(Wait::Encoder),
            wait_outbox: wait(Wait::Outbox),
            wait_stalled: wait(Wait::Stalled),
            wait_bytes: wait(Wait::Bytes),
            wait_most: wait(Wait::Most),
            wait_queue: wait(Wait::Queue),
            wait_window: wait(Wait::Window),
            motions: self.motions,
            summed: self.summed,
            wheels: self.wheels,
            presses: self.presses,
            dg_carrier: self.datagrams.carrier.unwrap_or("none"),
            dg_size: self.datagrams.size,
            dg_seconds: self.datagrams.on_total.as_secs_f32(),
            dg_attempts: self.datagrams.attempts,
            dg_fallbacks: self.datagrams.fallbacks,
            dg_refused: self.datagrams.refused,
            dg_recovers: self.datagrams.counts.recovers,
            dg_recover_keys: self.datagrams.counts.recover_keys,
            dg_loss_events: self.datagrams.loss_events,
            dg_bytes: self.datagrams.counts.bytes,
            dg_parity_bytes: self.datagrams.counts.parity_bytes,
            dg_dropped: self.datagrams.counts.dropped,
            dg_pace_least_kbps: self
                .datagrams
                .pace_least_bps
                .map_or(0, |bps| u32::try_from(bps / 1000).unwrap_or(u32::MAX)),
            // The tally does not know the route: the session sets the route its pipe ran on.
            route: RelayRoute::Proxied,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A long session's samples stay within the bound: past it every other one is dropped and
    /// only every second, then fourth, new one kept, and the percentiles are nearest-rank over what
    /// is kept.
    #[test]
    fn a_long_sample_stays_bounded_and_keeps_every_nth() {
        let mut kept = Kept::default();
        for value in 0..5000 {
            kept.push(Duration::from_millis(value));
        }
        // Thinned at the 2049th sample (to every 2nd) and at the 4097th (to every 4th): the
        // multiples of 4 below 5000.
        assert_eq!(kept.samples.len(), 1250);
        assert!(kept
            .samples
            .iter()
            .all(|sample| sample.as_millis().is_multiple_of(4)));
        // Rank 625 and 1125 of 1250.
        assert_eq!(kept.spread_ms(), [0, 2496, 4496, 4996]);
        let mut few = Kept::default();
        for value in [30, 10, 20, 50, 40] {
            few.push(Duration::from_millis(value));
        }
        assert_eq!(few.spread_ms(), [10, 30, 50, 50]);
        assert_eq!(Kept::default().spread_ms(), [0; 4]);
    }

    /// The line says the ceiling in force when the session ended, after `stalls=`: none before a
    /// ceiling is applied and none again once it is removed.
    #[test]
    fn the_line_says_the_ceiling_in_force_at_the_end() {
        let end = Instant::now();
        let mut pace = Pace::new(None);
        let line = |pace: &Pace| {
            Tally::default()
                .summary(pace, &Sizer::default(), end)
                .to_string()
        };
        assert!(line(&pace).contains(" stalls=0 ceiling_kbps=0 rtt_ms="));
        pace.set_ceiling(Some(24_000_000), end);
        assert!(line(&pace).contains(" stalls=0 ceiling_kbps=24000 rtt_ms="));
        pace.set_ceiling(None, end);
        assert!(line(&pace).contains(" stalls=0 ceiling_kbps=0 rtt_ms="));
    }

    /// The line says what the encoder took and what the sizer did right after `drain_ms=`, and a
    /// session whose sizer never moved reads a cap of 1000 on both ends.
    #[test]
    fn the_line_says_the_encoder_and_the_sizer_after_the_drain() {
        let line = Tally::default()
            .summary(&Pace::new(None), &Sizer::default(), Instant::now())
            .to_string();
        assert!(
            line.contains(
                " drain_ms=0/0/0 encode_ms=0/0/0 size_cuts=0 size_raises=0 size_cap=1000/1000 \
                 aged=0 age_ask_us=0/0/0/0 age_sent_us=0/0/0/0 wait_pace="
            ),
            "{line}"
        );
    }

    /// A wait whose reason changes is attributed turn by turn: each reason gets the time from the
    /// turn that recorded it to the next turn, and a reason's count rises when a wait begins with
    /// it or changes to it. A turn with nothing held ends the wait.
    #[test]
    fn a_wait_is_attributed_turn_by_turn_to_the_reason_that_held_it() {
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let mut tally = Tally::default();
        tally.turn(at(0), Some(Wait::Encoder));
        tally.turn(at(10), Some(Wait::Encoder));
        tally.turn(at(30), Some(Wait::Outbox));
        tally.turn(at(35), Some(Wait::Encoder));
        tally.turn(at(36), None);
        tally.turn(at(100), Some(Wait::Window));
        tally.turn(at(104), None);
        let summary = tally.summary(&Pace::new(None), &Sizer::default(), at(200));
        assert_eq!(summary.wait_encoder, (2, 31));
        assert_eq!(summary.wait_outbox, (1, 5));
        assert_eq!(summary.wait_window, (1, 4));
        assert_eq!(summary.wait_pace, (0, 0));
    }

    fn video_frame(asked_at: Instant, aged: Option<Aged>) -> Sent {
        Sent {
            asked_at,
            size: (640, 360),
            payload_bytes: 1000,
            is_video: true,
            is_key: false,
            aged,
        }
    }

    /// A frame whose picture was captured counts how old it was when its encode was submitted, at
    /// `frame_sent`, and how old when all its messages were with the writer, at `outbox_drained`,
    /// both from the same capture; a frame with no capture time (JPEG, a re-encode of a picture the
    /// guest has) counts neither, and the line says them in microseconds after the sizer's fields.
    #[test]
    fn a_frame_counts_its_age_at_the_ask_and_when_sent_and_one_without_a_capture_counts_none() {
        let base = Instant::now();
        let at = |ms| base + Duration::from_millis(ms);
        let mut tally = Tally::default();
        let aged = |captured, submitted| {
            Some(Aged {
                captured: at(captured),
                submitted: at(submitted),
            })
        };
        tally.frame_sent(video_frame(at(10), aged(0, 12)), 1_000_000, at(30));
        tally.frame_sent(video_frame(at(40), None), 1_000_000, at(50));
        tally.frame_sent(video_frame(at(60), aged(55, 58)), 1_000_000, at(70));
        tally.outbox_drained(at(100));
        let summary = tally.summary(&Pace::new(None), &Sizer::default(), at(200));
        assert_eq!(summary.frames, 3);
        assert_eq!(summary.aged, 2);
        // Asks at 12 ms and 3 ms; sent at 100 ms and 45 ms: least, median, 90th, greatest.
        assert_eq!(summary.age_ask_us, [3000, 3000, 12_000, 12_000]);
        assert_eq!(summary.age_sent_us, [45_000, 45_000, 100_000, 100_000]);
        assert!(
            summary
                .to_string()
                .contains(" aged=2 age_ask_us=3000/3000/12000/12000 age_sent_us=45000/45000/100000/100000 wait_pace="),
            "{summary}"
        );
    }

    /// With no frame carrying a capture time the line says zeros, as a source that cannot say
    /// reports.
    #[test]
    fn a_session_with_no_capture_times_says_zero_ages() {
        let base = Instant::now();
        let mut tally = Tally::default();
        tally.frame_sent(video_frame(base, None), 1_000_000, base);
        tally.outbox_drained(base);
        let line = tally
            .summary(&Pace::new(None), &Sizer::default(), base)
            .to_string();
        assert!(
            line.contains(" aged=0 age_ask_us=0/0/0/0 age_sent_us=0/0/0/0 wait_pace="),
            "{line}"
        );
    }
}
