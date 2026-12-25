//! The frames a session delivered to its presenter, with the stage times of each (the
//! standalone Direct session design, "Observability"), for the probe and the session journal.
//!
//! Every stage is stamped once, on the core's one clock: the endpoint stamps receipt and
//! completion, the core stamps the frame as it hands it to the presenter, and the presenter
//! stamps decode and present through `rdx_viewer_now_us`. A journal record gives
//! `complete_us` as it is and every other stage as microseconds from it, as the presenter's
//! reports measure them, which keeps a record within 512 bytes. A frame is final when it was
//! presented, when its decode failed, or when it was skipped: a later frame of its attempt
//! was presented without it, or its attempt ended first. Final frames go to the journal,
//! at most 240 a second.
//!
//! Lock order: the frame path's reports lock may be held when this lock is taken, never the
//! other way round. Nothing here calls out while holding it except the journal's queue, which
//! never waits.

use crate::journal::{locked, Journal};
use rdx_direct_media::viewer::DmFrame;
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant};

/// How many of the newest frames are kept.
const KEPT: usize = 256;
/// The most `frame` records written in one second.
const RECORDS_PER_SECOND: u32 = 240;
/// A stage further than this from a frame's completion is nonsense, and is held to it.
const MAX_OFFSET_US: i64 = 99_999_999;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum Outcome {
    #[default]
    Pending,
    Presented,
    /// The presenter could not decode it.
    Failed,
    /// Replaced before it was shown, or its attempt ended first.
    Skipped,
}

impl Outcome {
    fn name(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Presented => "presented",
            Self::Failed => "failed",
            Self::Skipped => "skipped",
        }
    }
}

/// The host's side of a frame, on the viewer's clock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct HostTimes {
    pub capture_us: i64,
    pub encoded_us: i64,
    pub sent_first_us: i64,
    pub sent_last_us: i64,
    pub clock_error_us: u32,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct FrameRecord {
    /// Counts up over the session's frames.
    pub sequence: u64,
    pub attempt: u32,
    pub frame_id: u32,
    pub key: bool,
    pub bytes: u32,
    /// When the core handed the frame to the presenter.
    pub delivered_us: i64,
    pub host: Option<HostTimes>,
    pub recv_first_us: i64,
    pub recv_last_us: i64,
    pub complete_us: i64,
    pub decoded_us: Option<i64>,
    pub width: u32,
    pub height: u32,
    pub presented_us: Option<i64>,
    /// When it reached the glass; None when the presenter does not know.
    pub glass_us: Option<i64>,
    /// The mean luma of the probe rectangle, when the probe asked the presenter for it.
    pub luma: Option<f64>,
    was_sampled: bool,
    pub outcome: Outcome,
}

impl FrameRecord {
    /// The `frame` record of the session journal: numbers and the outcome's name. A stage
    /// is in microseconds from `complete_us` (negative before it), within a hundred seconds
    /// either way, and null where it did not happen or is not known. `presented_ms` is the
    /// exception: the moment on the viewer's clock in milliseconds, which is what a run's
    /// frame intervals are taken from.
    fn json(&self) -> Value {
        let from_complete = |at: i64| {
            at.saturating_sub(self.complete_us)
                .clamp(-MAX_OFFSET_US, MAX_OFFSET_US)
        };
        let stage = |at: Option<i64>| at.map(from_complete);
        let mut record = json!({
            "attempt": self.attempt,
            "frame_id": self.frame_id,
            "key": self.key,
            "bytes": self.bytes,
            "width": self.width,
            "height": self.height,
            "complete_us": self.complete_us,
            "recv_first": from_complete(self.recv_first_us),
            "recv_last": from_complete(self.recv_last_us),
            "decoded": stage(self.decoded_us),
            "presented_ms": self.presented_us.map(|at| at as f64 / 1000.0),
            "glass": stage(self.glass_us),
            "outcome": self.outcome.name(),
        });
        if let Some(host) = self.host {
            record["capture"] = from_complete(host.capture_us).into();
            record["encoded"] = from_complete(host.encoded_us).into();
            record["sent_first"] = from_complete(host.sent_first_us).into();
            record["sent_last"] = from_complete(host.sent_last_us).into();
            record["clock_error_us"] = host.clock_error_us.min(MAX_OFFSET_US as u32).into();
        }
        record
    }
}

#[derive(Default)]
struct State {
    next_sequence: u64,
    frames: VecDeque<FrameRecord>,
    /// The second `frame` records are counted in, and how many it has had.
    window: Option<(Instant, u32)>,
}

pub(crate) struct Ledger {
    state: Mutex<State>,
    changed: Condvar,
    journal: Option<Arc<Journal>>,
}

impl Ledger {
    pub(crate) fn new(journal: Option<Arc<Journal>>) -> Self {
        Self {
            state: Mutex::new(State::default()),
            changed: Condvar::new(),
            journal,
        }
    }

    /// A frame of `attempt` was handed to the presenter at `delivered_us`.
    pub(crate) fn delivered(&self, attempt: u32, frame: &DmFrame<'_>, delivered_us: i64) {
        let mut state = locked(&self.state);
        state.next_sequence += 1;
        let record = FrameRecord {
            sequence: state.next_sequence,
            attempt,
            frame_id: frame.frame_id,
            key: frame.key,
            bytes: u32::try_from(frame.data.len()).unwrap_or(u32::MAX),
            delivered_us,
            host: frame.host_times.map(|host| HostTimes {
                capture_us: host.capture_us,
                encoded_us: host.encoded_us,
                sent_first_us: host.sent_first_us,
                sent_last_us: host.sent_last_us,
                clock_error_us: host.clock_error_us,
            }),
            recv_first_us: frame.recv_first_us,
            recv_last_us: frame.recv_last_us,
            complete_us: frame.complete_us,
            decoded_us: None,
            width: 0,
            height: 0,
            presented_us: None,
            glass_us: None,
            luma: None,
            was_sampled: false,
            outcome: Outcome::Pending,
        };
        state.frames.push_back(record);
        while state.frames.len() > KEPT {
            if let Some(mut old) = state.frames.pop_front() {
                self.finish(&mut state, &mut old, Outcome::Skipped);
            }
        }
        self.changed.notify_all();
    }

    pub(crate) fn decoded(
        &self,
        attempt: u32,
        frame_id: u32,
        decoded_us: i64,
        width: u32,
        height: u32,
    ) {
        let mut state = locked(&self.state);
        if let Some(frame) = find(&mut state, attempt, frame_id) {
            frame.decoded_us = Some(decoded_us);
            frame.width = width;
            frame.height = height;
        }
        self.changed.notify_all();
    }

    /// The frame reached the display: it is final, and every earlier frame of its attempt
    /// that was not shown was skipped.
    pub(crate) fn presented(&self, attempt: u32, frame_id: u32, presented_us: i64, glass_us: i64) {
        let mut state = locked(&self.state);
        let Some(index) = position(&state, attempt, frame_id) else {
            return;
        };
        state.frames[index].presented_us = Some(presented_us);
        state.frames[index].glass_us = Some(glass_us).filter(|glass| *glass > 0);
        let mut skipped = Vec::new();
        for frame in state.frames.iter_mut().take(index) {
            if frame.attempt == attempt && frame.outcome == Outcome::Pending {
                frame.outcome = Outcome::Skipped;
                skipped.push(frame.clone());
            }
        }
        state.frames[index].outcome = Outcome::Presented;
        let shown = state.frames[index].clone();
        for frame in skipped.iter().chain([&shown]) {
            self.write(&mut state, frame);
        }
        self.changed.notify_all();
    }

    pub(crate) fn failed(&self, attempt: u32, frame_id: u32) {
        let mut state = locked(&self.state);
        let Some(index) = position(&state, attempt, frame_id) else {
            return;
        };
        if state.frames[index].outcome == Outcome::Pending {
            state.frames[index].outcome = Outcome::Failed;
            let frame = state.frames[index].clone();
            self.write(&mut state, &frame);
        }
        self.changed.notify_all();
    }

    /// No frame of `attempt` follows: those that were not shown were skipped.
    pub(crate) fn attempt_ended(&self, attempt: u32) {
        let mut state = locked(&self.state);
        let mut skipped = Vec::new();
        for frame in state.frames.iter_mut() {
            if frame.attempt == attempt && frame.outcome == Outcome::Pending {
                frame.outcome = Outcome::Skipped;
                skipped.push(frame.clone());
            }
        }
        for frame in &skipped {
            self.write(&mut state, frame);
        }
        self.changed.notify_all();
    }

    /// The count to pass to [`Self::since`] for the frames delivered after now.
    pub(crate) fn mark(&self) -> u64 {
        locked(&self.state).next_sequence
    }

    /// The frames delivered after `mark` that are still kept, oldest first.
    pub(crate) fn since(&self, mark: u64) -> Vec<FrameRecord> {
        let state = locked(&self.state);
        let after = |frame: &&FrameRecord| frame.sequence > mark;
        state.frames.iter().filter(after).cloned().collect()
    }

    /// The newest decoded frame whose luma the probe has not asked for, marked as asked.
    pub(crate) fn to_sample(&self) -> Option<(u32, u32)> {
        let mut state = locked(&self.state);
        let frame = state
            .frames
            .iter_mut()
            .rev()
            .find(|frame| frame.decoded_us.is_some() && !frame.was_sampled)?;
        frame.was_sampled = true;
        Some((frame.attempt, frame.frame_id))
    }

    pub(crate) fn set_luma(&self, attempt: u32, frame_id: u32, luma: f64) {
        let mut state = locked(&self.state);
        if let Some(frame) = find(&mut state, attempt, frame_id) {
            frame.luma = Some(luma);
        }
        self.changed.notify_all();
    }

    /// The luma of the newest frame the probe asked about, and that frame's size. None when
    /// the presenter could not say: the luma of an older frame is not what is on screen. A
    /// frame decoded since the probe last asked is a poll away, and hides nothing.
    pub(crate) fn latest_luma(&self) -> Option<(f64, u32, u32)> {
        let state = locked(&self.state);
        let frame = state.frames.iter().rev().find(|frame| frame.was_sampled)?;
        Some((frame.luma?, frame.width, frame.height))
    }

    /// Waits for the next change to the ledger, up to `timeout`.
    pub(crate) fn wait(&self, timeout: Duration) {
        let state = locked(&self.state);
        drop(
            self.changed
                .wait_timeout(state, timeout)
                .unwrap_or_else(PoisonError::into_inner),
        );
    }

    /// A frame left the kept ones without being final.
    fn finish(&self, state: &mut State, frame: &mut FrameRecord, outcome: Outcome) {
        if frame.outcome == Outcome::Pending {
            frame.outcome = outcome;
            self.write(state, frame);
        }
    }

    /// Writes a final frame to the journal, within 240 a second.
    fn write(&self, state: &mut State, frame: &FrameRecord) {
        let Some(journal) = &self.journal else {
            return;
        };
        let now = Instant::now();
        let (started, count) = state.window.get_or_insert((now, 0));
        if now.duration_since(*started) >= Duration::from_secs(1) {
            (*started, *count) = (now, 0);
        }
        if *count >= RECORDS_PER_SECOND {
            journal.note_dropped();
            return;
        }
        *count += 1;
        journal.record("frame", frame.json());
    }
}

fn position(state: &State, attempt: u32, frame_id: u32) -> Option<usize> {
    let is_frame = |frame: &FrameRecord| frame.attempt == attempt && frame.frame_id == frame_id;
    state.frames.iter().rposition(is_frame)
}

fn find(state: &mut State, attempt: u32, frame_id: u32) -> Option<&mut FrameRecord> {
    let index = position(state, attempt, frame_id)?;
    state.frames.get_mut(index)
}

#[cfg(test)]
mod tests;
