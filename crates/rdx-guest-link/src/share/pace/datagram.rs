//! The pace while video goes on datagrams (§8.1 and §8.2 of
//! `docs/superpowers/specs/2026-11-18-guest-datagram-lane-design.md`). One rate serves both paths
//! and carries across a switch either way; only its signals change. Frames sent as datagrams go
//! to their own ledger, never to the stream's, and are answered by FEEDBACK and RECOVER instead
//! of Shown. The ledger's ack deadline sets a hold of its own, which is never the stream's stall,
//! so sound goes on through it. None of this ends a session.

use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

use rdx_guest::datagram::FeedbackSignals;

use super::{Pace, Room, Samples, ACK_GRACE, LOWER_EVERY, RATE_SPAN, ROUND_TRIP_SPAN};

/// The standard span the loss assist counts frames and loss events over at >= 20 fps.
const LOSS_SPAN: Duration = Duration::from_secs(1);
/// Maximum lookback span for cadence-adaptive loss detection on low-fps (< 20 fps) streams.
const LOSS_SPAN_MAX: Duration = Duration::from_secs(3);
/// Elapsed low-cadence span before lowering the frame floor to [`LOSS_FRAMES_LOW_FPS`].
const LOSS_LOW_FPS_SPAN: Duration = Duration::from_secs(2);
/// The loss assist needs this many frames sent in [`LOSS_SPAN`] before it reads a share.
const LOSS_FRAMES: usize = 20;
/// Lowered frame floor once >= [`LOSS_LOW_FPS_SPAN`] elapses (covers 5–15 fps without firing on
/// 1 fps idle heartbeats).
const LOSS_FRAMES_LOW_FPS: usize = 8;
/// No raise within this of a loss-driven cut.
const RAISE_AFTER_LOSS: Duration = Duration::from_secs(1);
/// Recent datagram frames remembered for keyframe exemption, completing-burst wire lookup, and
/// completion-gated delivery credit.
const RECENT_FRAMES: usize = 64;
/// Maximum reassembly retention depth on the page (`RECOVERY_FRAMES_MAX = 24`); older uncredited
/// frames can never complete and are pruned.
const MAX_REASSEMBLY_HORIZON: u32 = 24;

/// A frame sent as datagrams and not yet answered.
struct Unanswered {
    number: u32,
    bytes: u64,
    is_key: bool,
    ack_deadline: Instant,
}

/// The datagram side of the pace, from the SWITCH to datagrams from `from` until the SWITCH back.
pub(super) struct Datagrams {
    from: u32,
    /// Sealed wire size in bytes of each datagram shard on this attempt (`attempt.size()`).
    datagram_size: u16,
    ledger: VecDeque<Unanswered>,
    ledger_bytes: u64,
    /// Sent frames `(frame_number, wire_bytes)` not yet credited as completed or evicted as lost,
    /// kept separate from `ledger` so `answered_through` retires ack deadlines without crediting
    /// incomplete or lost frames.
    uncredited: VecDeque<(u32, u64)>,
    /// Cumulative `frames_complete` last observed from `FEEDBACK`.
    last_frames_complete: u32,
    /// The ledger's oldest frame passed its ack deadline: pictures the session asks on its own
    /// wait until every frame is answered.
    is_held: bool,
    /// The one-way delays FEEDBACK sampled over the last ten seconds.
    owds: Samples<i32>,
    /// Recent `(frame_number, behind_key, completing_burst_wire)` entries for OWD queue
    /// compensation (completing burst only, never whole-frame or cross-frame carryover).
    recent_frames: VecDeque<(u32, bool, Duration)>,
    /// Recently delivered `(at, bytes)` samples over [`RATE_SPAN`] for live `measured_kbps`.
    delivered_samples: VecDeque<(Instant, u64)>,
    /// When each frame of the last [`LOSS_SPAN_MAX`] was sent, and the loss events heard in it.
    sends: VecDeque<Instant>,
    losses: VecDeque<(Instant, u32)>,
    loss_since_cut: bool,
    loss_cut_at: Option<Instant>,
    /// Optional `pace_bps` cap while video is on datagrams (§8.3); `None` on WebRTC P2P or after
    /// a Manual lift so SCTP congestion control or Manual presets are never trapped by spread caps.
    carry_cap: Option<u32>,
}

impl Pace {
    /// Video goes as datagrams from frame `from` on, with shard wire size `datagram_size`, under
    /// an optional carry cap `pace_bps`.
    pub(in crate::share) fn move_to_datagrams(
        &mut self,
        from: u32,
        datagram_size: u16,
        pace_bps: Option<u64>,
        now: Instant,
    ) {
        // The pass's key frame goes past the stream's stall; the stall stays the stream's, and
        // the datagram hold alone holds asks from here, so sound goes on (§8.1).
        self.stalled = None;
        self.calm_clean = None;
        self.jitter.reset_bucket();
        self.datagrams = Some(Datagrams {
            from,
            datagram_size,
            ledger: VecDeque::new(),
            ledger_bytes: 0,
            uncredited: VecDeque::with_capacity(RECENT_FRAMES),
            last_frames_complete: 0,
            is_held: false,
            owds: Samples::new(ROUND_TRIP_SPAN),
            recent_frames: VecDeque::with_capacity(RECENT_FRAMES),
            delivered_samples: VecDeque::new(),
            sends: VecDeque::new(),
            losses: VecDeque::new(),
            loss_since_cut: false,
            loss_cut_at: None,
            carry_cap: pace_bps.map(carry_cap),
        });
        self.rebound(now);
    }

    pub(in crate::share) fn is_on_datagrams(&self) -> bool {
        self.datagrams.is_some()
    }

    pub(in crate::share) fn is_datagram_held(&self) -> bool {
        self.datagrams.as_ref().is_some_and(|dg| dg.is_held)
    }

    pub(super) fn datagram_in_flight(&self) -> Option<usize> {
        self.datagrams.as_ref().map(|dg| dg.ledger.len())
    }

    /// Clears stale datagram carry cap and loss lockout when entering/raising Manual mode.
    pub(super) fn clear_datagram_for_manual(&mut self) {
        if let Some(dg) = self.datagrams.as_mut() {
            dg.carry_cap = None;
            dg.loss_cut_at = None;
            dg.loss_since_cut = false;
        }
    }

    /// Updates or clears the datagram carry cap (`None` disables carry capping, e.g. on WebRTC
    /// P2P or Manual presets).
    pub(in crate::share) fn set_carry_cap(&mut self, pace_bps: Option<u64>, now: Instant) {
        let cap = pace_bps.map(carry_cap);
        let Some(datagrams) = self.datagrams.as_mut().filter(|dg| dg.carry_cap != cap) else {
            return;
        };
        datagrams.carry_cap = cap;
        self.rebound(now);
    }

    pub(in crate::share) fn carry_cap(&self) -> Option<u32> {
        self.datagrams.as_ref().and_then(|dg| dg.carry_cap)
    }

    /// Recent datagram delivery throughput in bits/s over [`RATE_SPAN`], if at least 100 ms of
    /// delivered frames are in the window.
    pub(super) fn datagram_measured_bps(&self, now: Instant) -> Option<u64> {
        let dg = self.datagrams.as_ref()?;
        let mut samples = dg
            .delivered_samples
            .iter()
            .filter(|(at, _)| now.saturating_duration_since(*at) <= RATE_SPAN);
        let &(first_at, first_bytes) = samples.next()?;
        let span = now.saturating_duration_since(first_at);
        if span < Duration::from_millis(100) {
            return None;
        }
        let bytes = u128::from(first_bytes) + samples.map(|(_, b)| u128::from(*b)).sum::<u128>();
        let bps = bytes * 8 * 1_000_000_000 / span.as_nanos();
        Some(u64::try_from(bps).unwrap_or(u64::MAX))
    }

    /// The least round trip of the stream's Shown over ten seconds, which a probe is judged by.
    pub(in crate::share) fn least_round_trip(&self) -> Option<Duration> {
        self.round_trips.least()
    }

    /// A PONG's round trip, the datagram ack deadline's baseline.
    pub(in crate::share) fn datagram_round_trip(&mut self, round_trip: Duration, now: Instant) {
        self.datagram_round_trips.push(now, round_trip);
    }

    /// Frame `number`, of `wire_bytes` total sealed wire bytes (`(k + m) * datagram_size`) and
    /// `completing_burst_bytes` in the completing burst, went to the lane as datagrams at `now`.
    /// Full `wire_bytes` feeds ack deadlines, delivery throughput, and `Load`; only the completing
    /// burst's extra wire serialization (above the single baseline shard already present in
    /// `owds.least()`) is subtracted from completing-shard OWD.
    pub(in crate::share) fn datagram_sent(
        &mut self,
        number: u32,
        wire_bytes: u64,
        completing_burst_bytes: u64,
        is_key: bool,
        now: Instant,
    ) {
        let per_second = (u64::from(self.rate) / 8).max(1);
        let effective_rate = self.datagram_effective_rate(now, per_second);
        let baseline = self.datagram_round_trips.least().unwrap_or(LOWER_EVERY);
        let Some(datagrams) = self.datagrams.as_mut() else {
            return;
        };
        let behind_key = is_key || datagrams.ledger.iter().any(|frame| frame.is_key);
        let wire = wire_duration(
            datagrams.ledger_bytes.saturating_add(wire_bytes),
            per_second,
        );
        let expected_wire = completing_burst_wire(
            completing_burst_bytes,
            datagrams.datagram_size,
            effective_rate,
        );
        let ack_deadline = now + ACK_GRACE.max(baseline.saturating_mul(4).saturating_add(wire));
        datagrams.ledger.push_back(Unanswered {
            number,
            bytes: wire_bytes,
            is_key,
            ack_deadline,
        });
        datagrams.ledger_bytes = datagrams.ledger_bytes.saturating_add(wire_bytes);
        if datagrams.uncredited.len() >= RECENT_FRAMES {
            datagrams.uncredited.pop_front();
        }
        datagrams.uncredited.push_back((number, wire_bytes));
        if datagrams.recent_frames.len() >= RECENT_FRAMES {
            datagrams.recent_frames.pop_front();
        }
        datagrams
            .recent_frames
            .push_back((number, behind_key, expected_wire));
        datagrams.sends.push_back(now);
        trim(&mut datagrams.sends, now, LOSS_SPAN_MAX, |at| *at);
        self.load.sent(wire_bytes);
    }

    /// Updates the completing-burst serialization estimate for frame `number` once the burst
    /// sealing shard `k - 1` is actually emitted (handles mid-frame `pace_bps` / `burst_shards`
    /// changes accurately).
    pub(in crate::share) fn datagram_completing_burst(
        &mut self,
        number: u32,
        completing_burst_bytes: u64,
        now: Instant,
    ) {
        let per_second = (u64::from(self.rate) / 8).max(1);
        let effective_rate = self.datagram_effective_rate(now, per_second);
        let Some(datagrams) = self.datagrams.as_mut() else {
            return;
        };
        let expected_wire = completing_burst_wire(
            completing_burst_bytes,
            datagrams.datagram_size,
            effective_rate,
        );
        if let Some((_, _, wire)) = datagrams
            .recent_frames
            .iter_mut()
            .rev()
            .find(|(frame, _, _)| *frame == number)
        {
            *wire = expected_wire;
        }
    }

    /// Credits non-video encrypted datagram wire bytes (`PING`, `AUDIO`, `VIDEO_RETX`, `INPUT_ACK`)
    /// to `Load` while video is on datagrams so narrow links never blind `Load::can_be_cause()`.
    pub(in crate::share) fn datagram_wire_sent(&mut self, bytes: u64) {
        if self.is_on_datagrams() && bytes > 0 {
            self.load.sent(bytes);
        }
    }

    fn datagram_effective_rate(&self, now: Instant, per_second: u64) -> u64 {
        let measured_per_second = self
            .datagram_measured_bps(now)
            .map_or(0, |bps| bps / 8)
            .max(self.rates.greatest().unwrap_or(0));
        measured_per_second.max(per_second)
    }

    /// A RECOVER answered every frame up to `lost`, which counts as nothing delivered.
    pub(in crate::share) fn datagram_recovered(&mut self, lost: u32) {
        self.retire_ledger(lost);
        if let Some(datagrams) = self.datagrams.as_mut() {
            while datagrams
                .uncredited
                .front()
                .is_some_and(|(num, _)| *num <= lost)
            {
                datagrams.uncredited.pop_front();
            }
        }
    }

    /// Removes an aborted in-flight datagram frame from the ledger without crediting its bytes
    /// as delivered (e.g. when `HostEvent::Recover` aborts pacing a doomed newer frame `N > lost`).
    pub(in crate::share) fn datagram_abort(&mut self, number: u32) {
        let Some(datagrams) = self.datagrams.as_mut() else {
            return;
        };
        if let Some(pos) = datagrams
            .ledger
            .iter()
            .position(|frame| frame.number == number)
        {
            if let Some(frame) = datagrams.ledger.remove(pos) {
                datagrams.ledger_bytes = datagrams.ledger_bytes.saturating_sub(frame.bytes);
            }
            if datagrams.ledger.is_empty() {
                datagrams.is_held = false;
            }
        }
        datagrams.uncredited.retain(|(frame, _)| *frame != number);
        datagrams
            .recent_frames
            .retain(|(frame, _, _)| *frame != number);
    }

    /// One applied FEEDBACK: the frames it answers, completed delivery credit, its one-way delay
    /// and its loss events.
    pub(in crate::share) fn datagram_feedback(&mut self, signals: FeedbackSignals, now: Instant) {
        self.retire_ledger(
            signals
                .answered_through
                .max(signals.last_complete_frame_id()),
        );
        self.credit_completed(signals, now);
        let mut has_queue = false;
        let mut observed_owd_ns = None;
        if let Some(datagrams) = self.datagrams.as_mut() {
            if let Some((owd_frame, owd)) = signals.owd {
                let (behind_key, wire) = datagrams
                    .recent_frames
                    .iter()
                    .rev()
                    .find(|(num, _, _)| *num == owd_frame)
                    .map_or((false, Duration::ZERO), |(_, bk, w)| (*bk, *w));
                datagrams.owds.push(now, owd);
                if !behind_key {
                    let least = datagrams.owds.least().unwrap_or(owd);
                    let wire_us = i128::try_from(wire.as_micros()).unwrap_or(i128::MAX);
                    let excess_us = i128::from(owd.wrapping_sub(least).max(0));
                    let queue_us = excess_us.saturating_sub(wire_us);
                    self.queue += (queue_us * 1_000 - self.queue) / super::QUEUE_WEIGHT;
                    self.counted.queue(self.queue);
                    // Anchor jitter observation to `least + queue_us` (= `owd - min(wire, excess)`)
                    // so alternating 1-burst vs multi-burst frames on fast links never inject fake
                    // negative OWD spikes into `self.jitter`.
                    observed_owd_ns = Some((i128::from(least) + queue_us) * 1_000);
                    has_queue = true;
                }
            }
            if signals.new_loss_events > 0 {
                datagrams.losses.push_back((now, signals.new_loss_events));
                datagrams.loss_since_cut = true;
            }
            trim(&mut datagrams.losses, now, LOSS_SPAN_MAX, |(at, _)| *at);
            trim(&mut datagrams.sends, now, LOSS_SPAN_MAX, |at| *at);
            trim(
                &mut datagrams.delivered_samples,
                now,
                RATE_SPAN,
                |(at, _)| *at,
            );
        }
        if let Some(owd_ns) = observed_owd_ns {
            self.jitter.observe(now, owd_ns);
        }
        if self.is_loss_cut_due(signals.new_loss_events, now) {
            self.cut_for_loss(now);
        } else if has_queue && !self.is_after_loss_cut(now) {
            self.adapt(now);
        }
    }

    /// Leaving Datagram: the ledger is cleared without samples and its hold lifted, so nothing a
    /// silent datagram path left behind holds the frame that leaves it.
    pub(in crate::share) fn leave_datagrams(&mut self) {
        if let Some(datagrams) = self.datagrams.as_mut() {
            datagrams.ledger.clear();
            datagrams.ledger_bytes = 0;
            datagrams.uncredited.clear();
            datagrams.is_held = false;
        }
    }

    /// Video is back on the stream from frame `from`: the stream ledger drops every frame below it
    /// without a sample, so no deadline that passed while video was away can fire, and judges
    /// again from it.
    pub(in crate::share) fn back_to_stream(&mut self, from: u32, now: Instant) {
        if self.datagrams.take().is_none() {
            return;
        }
        self.datagram_round_trips = Samples::new(ROUND_TRIP_SPAN);
        self.retire_unsampled(from.saturating_sub(1));
        self.dropped_below = from;
        self.calm_clean = None;
        self.jitter.reset_bucket();
        self.rebound(now);
    }

    /// While video is on datagrams the stream ledger holds nothing: only the datagram hold does.
    pub(super) fn datagram_room(&self) -> Option<Room> {
        let datagrams = self.datagrams.as_ref()?;
        Some(if datagrams.is_held {
            Room::Held
        } else {
            Room::Yes
        })
    }

    /// A Shown that names a datagram frame retires every stream frame below the switch without a
    /// sample: their newest's round trip would be the time video spent away. True when it did.
    pub(super) fn shown_on_datagrams(&mut self, frame: u32) -> bool {
        if !self.datagrams.as_ref().is_some_and(|dg| frame >= dg.from) {
            return false;
        }
        self.retire_unsampled(frame);
        true
    }

    /// The datagram ack deadline: past it the hold is on and the rate falls as a stall's does,
    /// without the stall.
    pub(super) fn datagram_advance(&mut self, now: Instant) -> bool {
        let Some(datagrams) = self.datagrams.as_mut() else {
            return false;
        };
        let Some(deadline) = datagrams.ledger.front().map(|frame| frame.ack_deadline) else {
            return true;
        };
        if now >= deadline {
            datagrams.is_held = true;
            self.fall_since(deadline, now);
        }
        true
    }

    fn retire_unsampled(&mut self, through: u32) {
        while self
            .unshown
            .front()
            .is_some_and(|sent| sent.number <= through)
        {
            if let Some(sent) = self.unshown.pop_front() {
                self.unshown_bytes = self.unshown_bytes.saturating_sub(sent.bytes);
            }
        }
        self.last_shown = self.last_shown.max(through);
        if self.unshown.is_empty() {
            self.stalled = None;
        }
    }

    /// Retires every datagram frame up to `through` from the ack-deadline ledger without crediting
    /// delivery bytes.
    fn retire_ledger(&mut self, through: u32) {
        let Some(datagrams) = self.datagrams.as_mut() else {
            return;
        };
        while datagrams
            .ledger
            .front()
            .is_some_and(|frame| frame.number <= through)
        {
            let Some(frame) = datagrams.ledger.pop_front() else {
                break;
            };
            datagrams.ledger_bytes = datagrams.ledger_bytes.saturating_sub(frame.bytes);
        }
        if datagrams.ledger.is_empty() {
            datagrams.is_held = false;
        }
    }

    /// Credits delivered wire bytes ONLY for frames actually completed on the page (bounded by
    /// `last_complete_frame_id` and the delta of `frames_complete`), never blindly crediting lost
    /// or incomplete frames covered only by `seen_through`.
    fn credit_completed(&mut self, signals: FeedbackSignals, now: Instant) {
        let Some(datagrams) = self.datagrams.as_mut() else {
            return;
        };
        let complete_through = signals.last_complete_frame_id();
        let delta_complete = signals
            .frames_complete()
            .wrapping_sub(datagrams.last_frames_complete);
        datagrams.last_frames_complete = signals.frames_complete();
        let mut credited = 0u64;
        if delta_complete > 0 && complete_through > 0 {
            let eligible = datagrams
                .uncredited
                .iter()
                .filter(|(num, _)| *num <= complete_through)
                .count();
            let to_credit = eligible.min(delta_complete as usize);
            if to_credit == eligible {
                while datagrams
                    .uncredited
                    .front()
                    .is_some_and(|(num, _)| *num <= complete_through)
                {
                    if let Some((_, bytes)) = datagrams.uncredited.pop_front() {
                        credited = credited.saturating_add(bytes);
                    }
                }
            } else {
                let mut left = to_credit;
                let mut idx = datagrams.uncredited.len();
                while idx > 0 && left > 0 {
                    idx -= 1;
                    if datagrams.uncredited[idx].0 <= complete_through {
                        if let Some((_, bytes)) = datagrams.uncredited.remove(idx) {
                            credited = credited.saturating_add(bytes);
                            left -= 1;
                        }
                    }
                }
            }
        }
        let mut drop_lost = signals.new_loss_events as usize;
        while drop_lost > 0
            && datagrams
                .uncredited
                .front()
                .is_some_and(|(num, _)| *num <= signals.answered_through)
        {
            datagrams.uncredited.pop_front();
            drop_lost -= 1;
        }
        let horizon_floor = complete_through.saturating_sub(MAX_REASSEMBLY_HORIZON);
        while datagrams
            .uncredited
            .front()
            .is_some_and(|(num, _)| *num < horizon_floor)
        {
            datagrams.uncredited.pop_front();
        }
        if credited > 0 {
            self.delivered = self.delivered.saturating_add(credited);
            datagrams.delivered_samples.push_back((now, credited));
        }
    }

    /// Direct's cadence-adaptive loss rule at the pace's step: loss events above 1 % of frames
    /// over the last second at >= 20 fps (or over up to [`LOSS_SPAN_MAX`] with lowered floor
    /// [`LOSS_FRAMES_LOW_FPS`] once >= [`LOSS_LOW_FPS_SPAN`] elapses for 5–15 fps streams, without
    /// firing on 1 fps idle heartbeats), with a loss event since the last such cut, or a loss event
    /// while the queue is above QUEUE_LOW (loss rising with delay).
    fn is_loss_cut_due(&self, new_loss_events: u32, now: Instant) -> bool {
        let Some(datagrams) = self.datagrams.as_ref() else {
            return false;
        };
        if self
            .lowered_at
            .is_some_and(|at| now.saturating_duration_since(at) < LOWER_EVERY)
        {
            return false;
        }
        let frames_1s = datagrams
            .sends
            .iter()
            .rev()
            .take_while(|at| now.saturating_duration_since(**at) <= LOSS_SPAN)
            .count();
        let (frames, losses, min_frames) = if frames_1s >= LOSS_FRAMES {
            let losses_1s: u64 = datagrams
                .losses
                .iter()
                .rev()
                .take_while(|(at, _)| now.saturating_duration_since(*at) <= LOSS_SPAN)
                .map(|(_, n)| u64::from(*n))
                .sum();
            (frames_1s, losses_1s, LOSS_FRAMES)
        } else {
            let losses: u64 = datagrams.losses.iter().map(|(_, n)| u64::from(*n)).sum();
            let span = datagrams.sends.front().map_or(Duration::ZERO, |first| {
                now.saturating_duration_since(*first)
            });
            let min_frames = if span >= LOSS_LOW_FPS_SPAN {
                LOSS_FRAMES_LOW_FPS
            } else {
                LOSS_FRAMES
            };
            (datagrams.sends.len(), losses, min_frames)
        };
        let is_share =
            datagrams.loss_since_cut && frames >= min_frames && losses * 100 > frames as u64;
        let is_rising = new_loss_events > 0 && self.queue > self.queue_low_ns();
        is_share || is_rising
    }

    fn cut_for_loss(&mut self, now: Instant) {
        self.rate = (self.rate / 4 * 3).max(super::LEAST_RATE).min(self.bound());
        self.lowered_at = Some(now);
        self.calm_clean = None;
        self.measured_from = Some((now, self.delivered));
        self.counted.loss_cut(self.rate);
        if let Some(datagrams) = self.datagrams.as_mut() {
            datagrams.loss_cut_at = Some(now);
            datagrams.loss_since_cut = false;
        }
    }

    pub(in crate::share) fn is_after_loss_cut(&self, now: Instant) -> bool {
        self.datagrams
            .as_ref()
            .and_then(|dg| dg.loss_cut_at)
            .is_some_and(|at| now.saturating_duration_since(at) < RAISE_AFTER_LOSS)
    }
}

fn carry_cap(pace_bps: u64) -> u32 {
    u32::try_from(pace_bps).unwrap_or(u32::MAX)
}

/// Wire serialization duration of the extra shards in the completing burst beyond the single
/// baseline shard already included in `owds.least()`.
fn completing_burst_wire(
    completing_burst_bytes: u64,
    datagram_size: u16,
    bytes_per_second: u64,
) -> Duration {
    wire_duration(
        completing_burst_bytes.saturating_sub(u64::from(datagram_size)),
        bytes_per_second,
    )
}

fn wire_duration(bytes: u64, bytes_per_second: u64) -> Duration {
    Duration::from_nanos(
        u64::try_from(u128::from(bytes) * 1_000_000_000 / u128::from(bytes_per_second))
            .unwrap_or(u64::MAX),
    )
}

/// Drops what is older than `span` from the front.
fn trim<T>(kept: &mut VecDeque<T>, now: Instant, span: Duration, at: impl Fn(&T) -> Instant) {
    while kept
        .front()
        .is_some_and(|item| now.saturating_duration_since(at(item)) > span)
    {
        kept.pop_front();
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use rdx_guest::datagram::FeedbackSignals;

    use super::super::{Pace, Room, START_RATE};
    use super::LOSS_FRAMES;

    /// The capacity estimate's start: no cap below the rates these tests reach.
    const PACE_BPS: u64 = 200_000_000;
    const SHARD_SIZE: u16 = 1_148;

    fn answering(through: u32, new_loss_events: u32) -> FeedbackSignals {
        FeedbackSignals {
            feedback: Default::default(),
            seen_through: through,
            answered_through: through,
            owd: None,
            new_loss_events,
            spread: None,
        }
    }

    /// A datagram frame unanswered past its ack deadline holds the session's own asks and lowers
    /// the rate as a stall does, but it is not the stream's stall, which would silence sound; the
    /// FEEDBACK that answers it lifts the hold (§8.1).
    #[test]
    fn an_unanswered_datagram_frame_holds_asks_without_stalling_the_stream() {
        let start = Instant::now();
        let mut pace = Pace::new(None);
        pace.move_to_datagrams(1, SHARD_SIZE, Some(PACE_BPS), start);
        pace.datagram_sent(1, 10_000, u64::from(SHARD_SIZE), false, start);
        let late = start + Duration::from_secs(1);
        pace.advance(late);
        assert_eq!(pace.room(), Room::Held);
        assert!(!pace.is_stalled(), "the stream is not stalled");
        assert!(pace.rate().bits_per_second < START_RATE);
        pace.datagram_feedback(answering(1, 0), late);
        assert_eq!(pace.room(), Room::Yes);
    }

    /// The loss assist cuts the rate by a quarter for loss events above 1 % of the last second's
    /// frames once at least twenty went, and not with fewer (§8.2).
    #[test]
    fn loss_above_a_share_of_enough_frames_cuts_the_rate_by_a_quarter() {
        for (frames, cuts) in [(LOSS_FRAMES, true), (LOSS_FRAMES - 1, false)] {
            let start = Instant::now();
            let mut pace = Pace::new(None);
            pace.move_to_datagrams(1, SHARD_SIZE, Some(PACE_BPS), start);
            let at = |frame: u32| start + Duration::from_millis(u64::from(frame) * 10);
            let last = u32::try_from(frames).expect("a test's frames");
            for frame in 1..=last {
                pace.datagram_sent(
                    frame,
                    u64::from(SHARD_SIZE),
                    u64::from(SHARD_SIZE),
                    false,
                    at(frame),
                );
            }
            pace.datagram_feedback(answering(last, 1), at(last));
            let rate = pace.rate().bits_per_second;
            assert_eq!(rate == START_RATE / 4 * 3, cuts, "{frames} frames: {rate}");
        }
    }

    /// A pass's key frame goes past a stalled stream, and the switch it makes leaves the stall
    /// behind: sound, which a stall pauses and clears, goes on with video on datagrams (§8.1).
    #[test]
    fn a_switch_made_while_the_stream_was_stalled_leaves_the_stall_behind() {
        let start = Instant::now();
        let mut pace = Pace::new(None);
        pace.sent(1, 10_000, 10_000, true, start);
        let late = start + Duration::from_secs(2);
        pace.advance(late);
        assert!(
            pace.is_stalled(),
            "an unanswered stream frame stalls the stream"
        );
        pace.move_to_datagrams(2, SHARD_SIZE, Some(PACE_BPS), late);
        assert!(!pace.is_stalled());
        assert_eq!(pace.room(), Room::Yes);
    }

    /// Stale is judged on the stream only: never while video is on datagrams, and once it is back
    /// from F' the stream's frames from before the switch are gone without a sample (§8.1).
    #[test]
    fn stream_frames_from_before_datagrams_are_never_judged_stale() {
        let start = Instant::now();
        let mut pace = Pace::new(None);
        pace.enable_progress().expect("progress");
        pace.sent(1, 10_000, 10_000, true, start);
        let later = start + Duration::from_secs(60);
        assert!(
            pace.retirement_due(later),
            "a stream frame unanswered so long is stale"
        );
        pace.move_to_datagrams(2, SHARD_SIZE, Some(PACE_BPS), start);
        assert!(!pace.retirement_due(later));
        pace.back_to_stream(9, later);
        assert!(!pace.retirement_due(later));
        assert!(!pace.is_stalled());
    }

    /// Datagram OWD queue accounting exempts keyframes (`behind_key`), subtracts completing-burst
    /// serialization time, tracks `loss_cuts` + `last_cut_reason` separately from queue cuts,
    /// and Manual lift bypasses and clears stale `carry_cap` while respecting explicit user caps.
    #[test]
    fn datagram_owd_exempts_keyframes_and_burst_wire_tracks_loss_cuts_and_lifts_manual_carry_cap() {
        use rdx_guest::PaceCutReason;

        let start = Instant::now();
        let mut pace = Pace::new(None);
        pace.move_to_datagrams(1, SHARD_SIZE, Some(PACE_BPS), start);

        // Seed baseline OWD (20 ms) with a small non-key delta.
        let mut now = start;
        pace.datagram_sent(1, 2_000, u64::from(SHARD_SIZE), false, now);
        now += Duration::from_millis(20);
        pace.datagram_feedback(
            FeedbackSignals {
                owd: Some((1, 20_000)),
                ..answering(1, 0)
            },
            now,
        );

        // Keyframe + delta behind it with +120 ms OWD spike must not inflate queue or cut rate.
        for round in 0..4u32 {
            let kf = 2 + round * 2;
            let after = kf + 1;
            now += Duration::from_millis(250);
            pace.datagram_sent(kf, 90_000, 4 * u64::from(SHARD_SIZE), true, now);
            pace.datagram_sent(
                after,
                10_000,
                4 * u64::from(SHARD_SIZE),
                false,
                now + Duration::from_millis(16),
            );
            now += Duration::from_millis(140);
            pace.datagram_feedback(
                FeedbackSignals {
                    owd: Some((kf, 140_000)),
                    ..answering(kf, 0)
                },
                now,
            );
            pace.datagram_feedback(
                FeedbackSignals {
                    owd: Some((after, 140_000)),
                    ..answering(after, 0)
                },
                now + Duration::from_millis(10),
            );
        }
        assert_eq!(pace.rate().bits_per_second, START_RATE);
        assert_eq!(pace.counted().cuts(), 0);
        assert_eq!(pace.counted().last_cut_reason(), PaceCutReason::None);

        // Completing 4-shard burst at 8 Mbps adds 3 extra shards = 3.444 ms serialization above
        // the 1-shard baseline; arriving at baseline + completing-burst wire stays queue-clean.
        let burst_base = now + Duration::from_millis(300);
        pace.datagram_sent(20, 35_000, 4 * u64::from(SHARD_SIZE), false, burst_base);
        now = burst_base + Duration::from_millis(30);
        pace.datagram_feedback(
            FeedbackSignals {
                owd: Some((20, 23_444)),
                ..answering(20, 0)
            },
            now,
        );
        assert!(
            pace.is_queue_clean(),
            "completing-burst wire serialization must not inflate queue (queue_ms={})",
            pace.queue_ms()
        );
        assert_eq!(pace.counted().cuts(), 0);

        // Loss cut increments `loss_cuts` (distinct from queue `cuts`) and sets `last_cut_reason = Loss`.
        let mut frame_no = 30u32;
        for _ in 0..LOSS_FRAMES {
            now += Duration::from_millis(10);
            pace.datagram_sent(
                frame_no,
                u64::from(SHARD_SIZE),
                u64::from(SHARD_SIZE),
                false,
                now,
            );
            frame_no += 1;
        }
        pace.datagram_feedback(answering(frame_no - 1, 1), now);
        assert_eq!(pace.counted().loss_cuts(), 1);
        assert_eq!(
            pace.counted().cuts(),
            0,
            "loss cut must not increment queue cuts"
        );
        assert_eq!(pace.counted().last_cut_reason(), PaceCutReason::Loss);

        // Crushed Auto carry_cap (1.1 Mbps) sets `CarryCap`, and switching to Manual SharpText
        // (12 Mbps floor, no user cap) bypasses & clears carry_cap immediately.
        now += Duration::from_millis(50);
        pace.set_carry_cap(Some(1_100_000), now);
        assert_eq!(pace.rate().bits_per_second, 1_100_000);
        assert_eq!(pace.carry_cap(), Some(1_100_000));
        assert_eq!(pace.counted().last_cut_reason(), PaceCutReason::CarryCap);

        pace.lift_for_manual(super::super::MANUAL_HIGH_PRIORITY_RATE, now);
        assert_eq!(
            pace.rate().bits_per_second,
            super::super::MANUAL_HIGH_PRIORITY_RATE
        );
        assert_eq!(pace.carry_cap(), None);
        assert_eq!(pace.counted().last_cut_reason(), PaceCutReason::None);

        // Explicit user bitrate cap is still respected on Manual lift.
        pace.limit(4_000, now);
        pace.set_carry_cap(Some(1_100_000), now);
        pace.lift_for_manual(super::super::MANUAL_HIGH_PRIORITY_RATE, now);
        assert_eq!(pace.rate().bits_per_second, 4_000_000);
        assert_eq!(pace.carry_cap(), None);
    }

    /// Datagram queue thresholds tighten `QUEUE_HIGH` to 15–25 ms so UDP/WebRTC congestion cuts
    /// rate promptly, while keeping stream `QUEUE_HIGH` at 40–85 ms.
    #[test]
    fn datagram_queue_high_cuts_at_15_to_25_ms_while_stream_stays_higher() {
        let start = Instant::now();
        let mut dg = Pace::new(None);
        dg.move_to_datagrams(1, SHARD_SIZE, Some(PACE_BPS), start);
        let mut now = start;
        dg.datagram_sent(1, u64::from(SHARD_SIZE), u64::from(SHARD_SIZE), false, now);
        now += Duration::from_millis(20);
        dg.datagram_feedback(
            FeedbackSignals {
                owd: Some((1, 20_000)),
                ..answering(1, 0)
            },
            now,
        );
        // Sustained +20 ms OWD queue exceeds datagram QUEUE_HIGH (15 ms) and cuts rate.
        for frame in 2..=12u32 {
            now += Duration::from_millis(50);
            dg.datagram_sent(
                frame,
                u64::from(SHARD_SIZE),
                u64::from(SHARD_SIZE),
                false,
                now,
            );
            dg.datagram_feedback(
                FeedbackSignals {
                    owd: Some((frame, 40_000)),
                    ..answering(frame, 0)
                },
                now + Duration::from_millis(40),
            );
        }
        assert!(
            dg.rate().bits_per_second < START_RATE,
            "20 ms datagram queue must cut rate below START_RATE (got {})",
            dg.rate().bits_per_second
        );
        assert!(dg.counted().cuts() >= 1);
    }

    /// H25: while on datagrams, `active_least_round_trip` and `lower_for_queue` use live
    /// `datagram_round_trips` (falling back to stream RTT only when unmeasured), so a 140 ms
    /// relayed TCP -> 5 ms P2P switch neither bloats BDP high-water nor stalls queue cuts, and
    /// a 10 ms stream -> 450 ms WAN datagram path holds queue cuts for one full datagram RTT.
    #[test]
    fn active_round_trip_and_queue_cut_hold_use_live_datagram_rtt_with_stream_fallback() {
        let start = Instant::now();
        let mut pace = Pace::new(None);
        // Seed stream RTT = 140 ms via Shown.
        pace.sent(1, 2_000, 2_000, true, start);
        pace.shown(1, start + Duration::from_millis(140));
        assert_eq!(pace.least_round_trip(), Some(Duration::from_millis(140)));

        // Switch to datagrams before any PONG sample: falls back cleanly to stream RTT (140 ms).
        let sw = start + Duration::from_millis(150);
        pace.move_to_datagrams(2, SHARD_SIZE, Some(PACE_BPS), sw);
        assert_eq!(
            pace.active_least_round_trip(),
            Some(Duration::from_millis(140))
        );

        // Live P2P PONG arrives with 5 ms RTT: `active_least_round_trip` immediately adopts 5 ms.
        pace.datagram_round_trip(Duration::from_millis(5), sw + Duration::from_millis(5));
        assert_eq!(
            pace.active_least_round_trip(),
            Some(Duration::from_millis(5))
        );

        // Now verify `lower_for_queue` holds for live datagram RTT (450 ms) rather than stale 10 ms
        // stream RTT: cut #1 fires at t0 + 60 ms, a second high-queue sample 250 ms later (> 200 ms
        // LOWER_EVERY, < 450 ms live datagram RTT) is held, and cut #2 fires once 450 ms elapse.
        let mut wan = Pace::new(None);
        wan.sent(1, 2_000, 2_000, true, start);
        wan.shown(1, start + Duration::from_millis(10));
        let t0 = start + Duration::from_millis(20);
        wan.move_to_datagrams(2, SHARD_SIZE, Some(PACE_BPS), t0);
        wan.datagram_round_trip(Duration::from_millis(450), t0);
        // Baseline OWD = 20 ms with 1-shard frame.
        wan.datagram_sent(2, u64::from(SHARD_SIZE), u64::from(SHARD_SIZE), false, t0);
        wan.datagram_feedback(
            FeedbackSignals {
                owd: Some((2, 20_000)),
                ..answering(2, 0)
            },
            t0 + Duration::from_millis(20),
        );
        // High OWD (+130 ms above baseline -> ~32 ms EWMA > 15 ms DG_QUEUE_HIGH) triggers cut #1.
        wan.datagram_sent(
            3,
            u64::from(SHARD_SIZE),
            u64::from(SHARD_SIZE),
            false,
            t0 + Duration::from_millis(50),
        );
        wan.datagram_feedback(
            FeedbackSignals {
                owd: Some((3, 150_000)),
                ..answering(3, 0)
            },
            t0 + Duration::from_millis(60),
        );
        assert_eq!(wan.counted().cuts(), 1, "first queue cut fired at t0+60ms");
        // 250 ms later (> LOWER_EVERY = 200 ms, < live datagram RTT = 450 ms): must NOT double-cut!
        wan.datagram_sent(
            4,
            u64::from(SHARD_SIZE),
            u64::from(SHARD_SIZE),
            false,
            t0 + Duration::from_millis(300),
        );
        wan.datagram_feedback(
            FeedbackSignals {
                owd: Some((4, 150_000)),
                ..answering(4, 0)
            },
            t0 + Duration::from_millis(310),
        );
        assert_eq!(
            wan.counted().cuts(),
            1,
            "lower_for_queue must hold for live 450 ms datagram RTT instead of stale 10 ms stream RTT"
        );
        // 450 ms after cut #1 (t0 + 510 ms): hold has elapsed and cut #2 fires.
        wan.datagram_sent(
            5,
            u64::from(SHARD_SIZE),
            u64::from(SHARD_SIZE),
            false,
            t0 + Duration::from_millis(500),
        );
        wan.datagram_feedback(
            FeedbackSignals {
                owd: Some((5, 150_000)),
                ..answering(5, 0)
            },
            t0 + Duration::from_millis(510),
        );
        assert_eq!(
            wan.counted().cuts(),
            2,
            "second cut fires after 450 ms RTT hold"
        );
    }

    /// M32: aborting an in-flight frame `N > lost` on `HostEvent::Recover(lost)` removes `N` from
    /// the datagram ledger so untransmitted bytes are neither falsely credited to `delivered` nor
    /// left orphaned to trigger a bogus ack-deadline hold/stall cut.
    #[test]
    fn datagram_abort_removes_orphaned_frame_without_crediting_bytes_or_triggering_hold() {
        let start = Instant::now();
        let mut pace = Pace::new(None);
        pace.move_to_datagrams(1, SHARD_SIZE, Some(PACE_BPS), start);
        pace.datagram_sent(1, 10_000, 4 * u64::from(SHARD_SIZE), true, start);
        pace.datagram_sent(
            2,
            50_000,
            4 * u64::from(SHARD_SIZE),
            false,
            start + Duration::from_millis(16),
        );
        assert_eq!(pace.in_flight(), 2);

        // RECOVER(lost=1) answers frame 1, and aborting in-flight frame 2 clears it from ledger.
        pace.datagram_recovered(1);
        pace.datagram_abort(2);
        assert_eq!(pace.in_flight(), 0);
        assert!(pace
            .datagram_measured_bps(start + Duration::from_millis(200))
            .is_none());

        // Advancing past frame 2's former ack deadline must NOT trigger Room::Held or rate cuts.
        let late = start + Duration::from_secs(2);
        pace.advance(late);
        assert_eq!(pace.room(), Room::Yes);
        assert_eq!(pace.rate().bits_per_second, START_RATE);
    }

    /// Item #6(b): completing-shard OWD already excludes earlier bursts, so multi-burst frames
    /// must subtract only the completing burst's extra serialization — never whole-frame wire or
    /// Lindley carryover that masks real congestion and injects fake jitter.
    #[test]
    fn multi_burst_owd_uses_completing_burst_without_masking_queue_or_inflating_jitter() {
        let start = Instant::now();
        let mut pace = Pace::new(None);
        pace.move_to_datagrams(1, SHARD_SIZE, Some(4_000_000), start);
        assert_eq!(pace.rate().bits_per_second, 4_000_000);

        let mut now = start;
        // Seed 20 ms baseline OWD on a 1-shard frame (1,148 B).
        pace.datagram_sent(1, u64::from(SHARD_SIZE), u64::from(SHARD_SIZE), false, now);
        now += Duration::from_millis(20);
        let mut complete = 1u32;
        let feedback_for = |frame: u32, owd_us: i32, frames_complete: u32| {
            let mut signals = answering(frame, 0);
            signals.feedback.last_complete_frame_id = frame;
            signals.feedback.highest_seen_frame_id = frame;
            signals.feedback.frames_complete = frames_complete;
            signals.owd = Some((frame, owd_us));
            signals
        };
        pace.datagram_feedback(feedback_for(1, 20_000, complete), now);

        // Alternate 1-shard (1,148 B) and 15-shard (17,220 B, 5 bursts of 3 shards) clean frames
        // across several 200 ms jitter buckets. At 4 Mbps, 2 extra shards in a 3-shard completing
        // burst add 4.592 ms (NOT 34.4 ms whole-frame wire!). Jitter must stay near zero.
        let mut frame = 1u32;
        for round in 0..16u32 {
            now += Duration::from_millis(50);
            frame += 1;
            complete += 1;
            let is_large = round % 2 == 1;
            let wire_bytes = if is_large {
                15 * u64::from(SHARD_SIZE)
            } else {
                u64::from(SHARD_SIZE)
            };
            let burst_bytes = if is_large {
                3 * u64::from(SHARD_SIZE)
            } else {
                u64::from(SHARD_SIZE)
            };
            let owd_us = if is_large { 24_592 } else { 20_000 };
            pace.datagram_sent(frame, wire_bytes, burst_bytes, false, now);
            pace.datagram_feedback(
                feedback_for(frame, owd_us, complete),
                now + Duration::from_millis(25),
            );
        }
        assert!(
            pace.jitter_us() <= 2_000,
            "alternating 1-burst vs multi-burst clean frames must not inject fake jitter (got {} us)",
            pace.jitter_us()
        );
        assert_eq!(pace.counted().cuts(), 0);

        // Now sustain +25 ms REAL network queue on 15-shard multi-burst frames (17,220 B at 4 Mbps
        // = 34.4 ms whole-frame wire, 4.59 ms completing-burst extra wire): real queue must cut rate.
        for _ in 0..12 {
            now += Duration::from_millis(60);
            frame += 1;
            complete += 1;
            pace.turn(now, false);
            pace.datagram_sent(
                frame,
                15 * u64::from(SHARD_SIZE),
                3 * u64::from(SHARD_SIZE),
                false,
                now,
            );
            pace.datagram_feedback(
                feedback_for(frame, 20_000 + 4_592 + 25_000, complete),
                now + Duration::from_millis(50),
            );
        }
        assert!(
            pace.rate().bits_per_second < 4_000_000,
            "real +25 ms queue on multi-burst frames must not be masked (rate={}, queue_ms={})",
            pace.rate().bits_per_second,
            pace.queue_ms()
        );
        assert!(pace.counted().cuts() >= 1);
    }

    /// Item #6(a): `seen_through` advancing past incomplete/lost frames must retire them from the
    /// ack-deadline ledger WITHOUT crediting uncompleted bytes to `delivered`, `measured_bps`, or
    /// `try_raise` `SPENT`.
    #[test]
    fn incomplete_and_lost_frames_seen_through_are_not_credited_as_delivered() {
        let start = Instant::now();
        let mut pace = Pace::new(None);
        pace.move_to_datagrams(1, SHARD_SIZE, Some(PACE_BPS), start);

        // Seed 20 ms clean baseline OWD on frame 1 so `adapt` enters `try_raise`.
        let mut now = start;
        pace.datagram_sent(1, u64::from(SHARD_SIZE), u64::from(SHARD_SIZE), false, now);
        now += Duration::from_millis(20);
        let mut seed = answering(1, 0);
        seed.feedback.last_complete_frame_id = 1;
        seed.feedback.highest_seen_frame_id = 1;
        seed.feedback.frames_complete = 1;
        seed.owd = Some((1, 20_000));
        pace.datagram_feedback(seed, now);
        let delivered_after_one = pace.delivered;

        // Send 60 frames over 1 s spending 100% of START_RATE, where the page only saw a shard
        // (`seen_through = f`) and completed ZERO frames (`last_complete_frame_id = 1`,
        // `frames_complete = 1`). None of those uncompleted bytes may be credited or raise rate.
        for frame in 2..=61u32 {
            now += Duration::from_millis(16);
            pace.datagram_sent(frame, 16_667, 4 * u64::from(SHARD_SIZE), false, now);
            let mut partial = answering(frame, 0);
            partial.feedback.last_complete_frame_id = 1;
            partial.feedback.highest_seen_frame_id = frame;
            partial.feedback.frames_complete = 1;
            partial.owd = Some((frame, 20_000));
            pace.datagram_feedback(partial, now + Duration::from_millis(10));
        }
        assert_eq!(
            pace.delivered, delivered_after_one,
            "uncompleted seen_through frames must not credit delivered bytes"
        );
        assert_eq!(
            pace.rate().bits_per_second,
            START_RATE,
            "uncompleted frames must not inflate SPENT and trigger try_raise"
        );
        assert_eq!(
            pace.room(),
            Room::Yes,
            "answered_through still retires ledger frames without holding"
        );

        // Mixed lost + completed: frame 62 (40 KB) lost, frame 63 (10 KB) completes. Only frame 63
        // may be credited.
        now += Duration::from_millis(50);
        pace.datagram_sent(62, 40_000, 4 * u64::from(SHARD_SIZE), false, now);
        now += Duration::from_millis(16);
        pace.datagram_sent(63, 10_000, 4 * u64::from(SHARD_SIZE), false, now);
        let mut mixed = answering(63, 1);
        mixed.feedback.last_complete_frame_id = 63;
        mixed.feedback.highest_seen_frame_id = 63;
        mixed.feedback.frames_complete = 2;
        mixed.feedback.loss_events = 1;
        pace.datagram_feedback(mixed, now + Duration::from_millis(20));
        assert_eq!(
            pace.delivered - delivered_after_one,
            10_000,
            "only completed frame 63 (10 KB) may be credited, not lost frame 62 (40 KB)"
        );
    }

    /// Item #7: low-fps (15 fps) streams detect sustained > 1% loss once >= 2 s elapse (extending
    /// lookback up to 3 s with lowered floor 8 frames), while 1 fps idle heartbeats do not cut.
    #[test]
    fn low_fps_sustained_loss_cuts_rate_while_idle_heartbeat_does_not() {
        // 15 fps stream over 2.5 s (~38 frames) with 2 loss events (~5% > 1%): must cut.
        let start = Instant::now();
        let mut pace = Pace::new(None);
        pace.move_to_datagrams(1, SHARD_SIZE, Some(PACE_BPS), start);
        let mut now = start;
        for frame in 1..=38u32 {
            now += Duration::from_millis(67);
            pace.datagram_sent(
                frame,
                u64::from(SHARD_SIZE),
                u64::from(SHARD_SIZE),
                false,
                now,
            );
            let new_loss = u32::from(frame == 20 || frame == 38);
            pace.datagram_feedback(answering(frame, new_loss), now);
        }
        assert!(
            pace.counted().loss_cuts() >= 1,
            "15 fps stream with sustained >1% loss over 2.5 s must trigger a loss cut"
        );
        assert!(pace.rate().bits_per_second < START_RATE);

        // 1 fps idle heartbeat over 3 s (4 frames < 8 floor) with 1 loss event: must NOT cut.
        let mut idle = Pace::new(None);
        idle.move_to_datagrams(1, SHARD_SIZE, Some(PACE_BPS), start);
        let mut idle_now = start;
        for frame in 1..=4u32 {
            idle_now += Duration::from_secs(1);
            idle.datagram_sent(
                frame,
                u64::from(SHARD_SIZE),
                u64::from(SHARD_SIZE),
                false,
                idle_now,
            );
            let new_loss = u32::from(frame == 4);
            idle.datagram_feedback(answering(frame, new_loss), idle_now);
        }
        assert_eq!(
            idle.counted().loss_cuts(),
            0,
            "1 fps idle heartbeat must not false-trigger a loss-share cut"
        );
        assert_eq!(idle.rate().bits_per_second, START_RATE);
    }
}
