//! The session's recent load on the path, on the link's clock: the bytes it handed the path and
//! how long the path held back a frame it wanted. It says whether a high queue can be the
//! session's own doing, which is when lowering its rate lowers what it sends.

use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

/// How far back the load is judged.
const LOAD_SPAN: Duration = Duration::from_secs(1);
/// With less history than this the load is not judged, and allows the cut: a session's first
/// moments lower their rate as they always did.
const LEAST_HISTORY: Duration = Duration::from_millis(250);
/// The least time between two marks.
const MARK_EVERY: Duration = Duration::from_millis(50);
/// The share of the rate (numerator, denominator) a session must have sent over the span for it
/// to count as spending its rate.
const LOWER_SPENT: (u128, u128) = (1, 2);
/// The share of the span (numerator, denominator) the path must have held a wanted frame back.
const LOWER_HELD: (u32, u32) = (1, 2);
const NANOS_PER_SECOND: u128 = 1_000_000_000;
const BITS_PER_BYTE: u128 = 8;

/// The load's totals at one moment.
struct Mark {
    at: Instant,
    sent: u64,
    held: Duration,
}

#[derive(Default)]
pub(super) struct Load {
    /// Bytes handed to the path.
    sent: u64,
    /// Time a wanted frame was held back by the path, up to the last turn.
    held: Duration,
    /// The turn that said the path holds a wanted frame, while the next has not come.
    held_since: Option<Instant>,
    /// Oldest first, at least [`MARK_EVERY`] apart; the oldest is the newest at or before a
    /// span ago.
    marks: VecDeque<Mark>,
}

impl Load {
    pub(super) fn sent(&mut self, bytes: u64) {
        self.sent = self.sent.saturating_add(bytes);
    }

    /// One turn of the session's loop at `now`, and whether real delivery backpressure
    /// (`Wait::Outbox`, `Wait::Stalled`, `Wait::Bytes`) holds back a frame the session wants
    /// until the next.
    pub(super) fn turn(&mut self, now: Instant, is_path_held: bool) {
        self.held = self.held_until(now);
        self.held_since = is_path_held.then_some(now);
        let is_due = self
            .marks
            .back()
            .is_none_or(|mark| now.saturating_duration_since(mark.at) >= MARK_EVERY);
        if is_due {
            self.marks.push_back(Mark {
                at: now,
                sent: self.sent,
                held: self.held,
            });
        }
        if let Some(span_ago) = now.checked_sub(LOAD_SPAN) {
            while self.marks.get(1).is_some_and(|next| next.at <= span_ago) {
                self.marks.pop_front();
            }
        }
    }

    fn held_until(&self, now: Instant) -> Duration {
        let running = self
            .held_since
            .map_or(Duration::ZERO, |since| now.saturating_duration_since(since));
        self.held.saturating_add(running)
    }

    /// Whether a high queue at `now` can be of the session's own sending at `rate`: it sent at
    /// least [`LOWER_SPENT`] of the rate over the last [`LOAD_SPAN`], or the path held back a
    /// frame it wanted for at least [`LOWER_HELD`] of it. Yes with too little history to judge.
    pub(super) fn can_be_cause(&self, rate: u32, now: Instant) -> bool {
        let Some(mark) = self.marks.front() else {
            return true;
        };
        let span = now.saturating_duration_since(mark.at);
        if span < LEAST_HISTORY {
            return true;
        }
        let bits = u128::from(self.sent.saturating_sub(mark.sent)) * BITS_PER_BYTE;
        let spends = bits * NANOS_PER_SECOND * LOWER_SPENT.1
            >= u128::from(rate) * span.as_nanos() * LOWER_SPENT.0;
        let held = self.held_until(now).saturating_sub(mark.held);
        let is_held = held.saturating_mul(LOWER_HELD.1) >= span.saturating_mul(LOWER_HELD.0);
        spends || is_held
    }
}
