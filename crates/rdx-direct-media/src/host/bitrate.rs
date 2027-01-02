//! Bitrate control and the QP cap (§7.7).

use std::collections::VecDeque;

use super::quality::Limits;
use crate::codec::VideoCodec;
use crate::consts::*;
use crate::fec::frame_ratio;
use crate::stats::percentile;

/// What a bitrate controller learned of its path, for the next attempt on it (§7.7): its target, and when it last
/// lowered it or the carry cap clamped it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct BitrateLearned {
    target: f64,
    last_decrease: i64,
    last_clamp: i64,
}

/// Outcome of one [`Bitrate::on_ecn`] update.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub(crate) struct EcnReaction {
    /// True when an RTT window closed and `alpha` updated.
    pub window_closed: bool,
    /// True when the closed RTT window contained at least one CE mark.
    pub window_had_ce: bool,
    /// True when `target` was proportionally reduced in this RTT window.
    pub decreased: bool,
    /// Current RFC 9331 L4S/Prague EWMA `alpha` in `[0.0, 1.0]`.
    pub alpha: f64,
}

/// RFC 9331 L4S / Prague EWMA gain `g = 1/16`.
const ECN_PRAGUE_G: f64 = 1.0 / 16.0;
const ECN_MIN_RTT_US: i64 = 10 * MS;
const ECN_DEFAULT_RTT_US: i64 = 25 * MS;

#[derive(Debug)]
pub(crate) struct Bitrate {
    /// The path's datagrams are a local network's (1400 bytes).
    is_local: bool,
    datagram_size: usize,
    /// The non-key FEC parity ratio r (§7.2, floored by the session's `fec_floor`) at the last evaluation.
    non_key_ratio: f64,
    /// The most the path's datagram size and the attempt's codec carry (§7.7): a `quality` session's limits may
    /// raise the ceiling up to it, never beyond.
    path_max: u32,
    /// The ceiling in effect: BITRATE_CEILING, or what a `quality` session's limits make of the path.
    ceiling: u32,
    /// BITRATE_FLOOR, or QUALITY_BITRATE_FLOOR in a `quality` session.
    floor: u32,
    /// The quantiser caps when free and when constrained (§7.7; by priority in a `quality` session).
    max_qp_free: u8,
    max_qp_constrained: u8,
    /// Whether a constrained path raises the cap. Off only while a manual session at priority 3 or 4 halves its
    /// frame rate first ("Controls").
    constrained_cap: bool,
    target: f64,
    /// The target the last attempt on this path ended with: a new attempt's first target is never above it.
    resumed: Option<f64>,
    last_emitted: Option<(u32, u8)>,
    /// (time, unwrapped owd_us), oldest first: the last DELAY_HISTORY, at most DELAY_SAMPLES_MAX.
    owd: VecDeque<(i64, i64)>,
    /// The candidates for the minimum of `owd`, as (sample number, unwrapped owd_us), both ascending: its front is
    /// the base, so no sample scans the history for it.
    minimum: VecDeque<(u64, i64)>,
    /// Long-horizon (60 s) rolling minimum buckets of `(bucket_start_us, min_owd_us)`, at most 6 buckets,
    /// anchoring `base()` so a multi-second standing queue does not erase itself after 10 s.
    base_buckets: VecDeque<(i64, i64)>,
    /// Delay samples taken, which numbers them.
    samples: u64,
    last_raw: Option<i32>,
    unwrapped: i64,
    overuse_streak: u32,
    /// A delay sample arrived that no overuse decrease answered yet. Evaluation runs on every FEEDBACK, and
    /// a version 2 viewer repeats its FEEDBACK with no new sample: a streak lowers the target once per sample.
    has_unanswered_delay: bool,
    last_decrease: i64,
    /// The newest evaluation at which the carry cap lowered the target.
    last_clamp: i64,
    last_increase: i64,
    /// (time, frames_complete, loss_events) cumulative from FEEDBACK.
    frames: VecDeque<(i64, u32, u32)>,
    /// The cumulative loss_events count a loss-driven decrease already answered: each event lowers the target
    /// at most once, however long it stays in the one-second window.
    losses_answered: Option<u32>,
    /// Media bytes accepted, for the application-limited check.
    media: VecDeque<(i64, usize)>,
    /// Receiver-acked wire bytes `(at_us, bytes)` over a short rolling window for GCC/BBR-style
    /// sudden bandwidth collapse convergence (`min(0.85 * target, 0.85 * acked_delivery_rate)`).
    delivered: VecDeque<(i64, u64)>,
    long_stats: Option<(i64, i64, i64)>,
    /// A key frame requested for a lost key frame uses the constrained cap until it is accepted (§7.6 rule 3).
    pub key_qp_override: bool,
    /// The key frame at a size change of a `quality` session uses the constrained cap too ("Auto policy"); the
    /// attempt arms and releases it.
    pub switch_qp_override: bool,
    /// Reusable buffer for queueing-delay percentile queries (`long_stats`, `on_delay`, `may_increase`).
    scratch: Vec<i64>,
    /// RFC 9331 L4S/Prague congestion-marking EWMA `alpha` in `[0.0, 1.0]`.
    ecn_alpha: f64,
    ecn_ect1_window: u64,
    ecn_ce_window: u64,
    ecn_window_start: i64,
    last_ecn_decrease: i64,
}

/// Recomputing the 10 s percentiles at most this often keeps the cost per sample small.
const LONG_STATS_REFRESH: i64 = 100 * MS;
/// Window over which short-lag inter-frame delay deltas measure path jitter (immune to slow standing queues).
const JITTER_DELTA_WINDOW: i64 = 5 * SECOND;
/// Max spacing between two consecutive samples whose delta counts toward path jitter.
const JITTER_DELTA_MAX_GAP: i64 = 500 * MS;
/// Long-horizon baseline window (6 × 10 s buckets = 60 s) so standing queues do not shift `base()` up in 10 s.
const BASE_BUCKET_SPAN: i64 = 10 * SECOND;
const BASE_HISTORY: i64 = 60 * SECOND;
/// Gentle recovery spacing and quiet hold when application-limited on a clean, unqueued path.
const APP_LIMITED_INCREASE_SPACING: i64 = SECOND;
const APP_LIMITED_DECREASE_HOLD: i64 = 3 * SECOND;
/// Rolling window and minimum observation span for receiver-acked delivery rate measurement.
const DELIVERED_WINDOW: i64 = 250 * MS;
const DELIVERED_MIN_SPAN: i64 = 120 * MS;
const DELIVERED_MIN_SAMPLES: usize = 3;
/// Maximum lookback span for loss-share detection when frame cadence is below 20 fps (e.g. 15 fps).
const LOSS_WINDOW_MAX: i64 = 3 * SECOND;
/// Minimum frames in 1 s for standard (>= 20 fps) loss-share detection.
const LOSS_MIN_FRAMES: u64 = 20;
/// Lowered frame floor once >= 2 s of low-cadence telemetry is observed (covers 5–15 fps streams
/// without false-triggering on 1 fps idle heartbeats).
const LOSS_MIN_FRAMES_LOW_FPS: u64 = 8;

/// The most delay samples kept: 10 s of one per frame at 409 frames a second. An honest viewer gives one per frame
/// at most, so only one that names frames faster than they are sent reaches it.
const DELAY_SAMPLES_MAX: usize = 4096;

impl Bitrate {
    /// The controller of an attempt at `datagram_size` in `codec`: what the path carries is the lower of what its
    /// datagrams carry and what the codec's encoder takes.
    pub fn new(datagram_size: usize, codec: VideoCodec) -> Self {
        let is_local = datagram_size >= DATAGRAM_LAN as usize;
        let carried = if is_local {
            BITRATE_CEILING_MAX_LAN
        } else {
            BITRATE_CEILING_MAX_DEFAULT
        };
        let path_max = carried.min(codec.encoder_max_bps());
        Self {
            is_local,
            datagram_size,
            non_key_ratio: frame_ratio(0.0, false, 1),
            path_max,
            ceiling: Limits::STEP1.ceiling_on(path_max),
            floor: BITRATE_FLOOR,
            max_qp_free: MAX_QP,
            max_qp_constrained: MAX_QP_CONSTRAINED,
            constrained_cap: true,
            target: BITRATE_START as f64,
            resumed: None,
            last_emitted: None,
            owd: VecDeque::new(),
            minimum: VecDeque::new(),
            base_buckets: VecDeque::new(),
            samples: 0,
            last_raw: None,
            unwrapped: 0,
            overuse_streak: 0,
            has_unanswered_delay: false,
            last_decrease: i64::MIN / 2,
            last_clamp: i64::MIN / 2,
            last_increase: i64::MIN / 2,
            frames: VecDeque::new(),
            losses_answered: None,
            media: VecDeque::new(),
            delivered: VecDeque::new(),
            long_stats: None,
            key_qp_override: false,
            switch_qp_override: false,
            scratch: Vec::new(),
            ecn_alpha: 0.0,
            ecn_ect1_window: 0,
            ecn_ce_window: 0,
            ecn_window_start: i64::MIN / 2,
            last_ecn_decrease: i64::MIN / 2,
        }
    }

    pub fn set_datagram_size(&mut self, datagram_size: usize) {
        self.datagram_size = datagram_size;
        self.is_local = datagram_size >= DATAGRAM_LAN as usize;
        let carried = if self.is_local {
            BITRATE_CEILING_MAX_LAN
        } else {
            BITRATE_CEILING_MAX_DEFAULT
        };
        self.path_max = self.path_max.min(carried);
        self.ceiling = self.ceiling.min(self.path_max).max(self.floor);
        self.target = self.target.min(self.ceiling as f64).max(self.floor as f64);
    }

    /// A `quality` session's bounds ("Controls", "Floors"): the floor, the ceiling the limits give on this path
    /// ([`Limits::ceiling_on`]), and the quantiser caps. The target is held inside the new floor and ceiling at
    /// once.
    pub fn set_limits(&mut self, limits: &Limits) {
        self.floor = limits.bitrate_floor;
        self.ceiling = limits.ceiling_on(self.path_max);
        self.max_qp_free = limits.max_qp;
        self.max_qp_constrained = limits.max_qp_constrained;
        self.constrained_cap = limits.constrained_cap;
        self.target = self.target.min(self.ceiling as f64).max(self.floor as f64);
    }

    /// A new attempt's first target: `start_bps`, or half the ceiling where that is higher on a local network's
    /// datagrams with a ceiling a person raised above the default; or the target the last attempt on its path ended
    /// with when that is lower; within the floor and the ceiling.
    pub fn start_at(&mut self, start_bps: u32) {
        let is_raised_lan = self.is_local && self.ceiling > BITRATE_CEILING;
        let start_bps = if is_raised_lan {
            start_bps.max(self.ceiling / 2)
        } else {
            start_bps
        };
        let start = self.resumed.map_or(f64::from(start_bps), |resumed| {
            resumed.min(f64::from(start_bps))
        });
        self.target = start.min(self.ceiling as f64).max(self.floor as f64);
    }

    pub fn learned(&self) -> BitrateLearned {
        BitrateLearned {
            target: self.target,
            last_decrease: self.last_decrease,
            last_clamp: self.last_clamp,
        }
    }

    /// A new attempt takes up what the last attempt on its path learned, before its first evaluation: the target
    /// it ended with when that is below `start_bps`, and when that attempt last lowered or clamped it, so the
    /// target is `limited` as long as it would have been and rises no sooner.
    pub fn resume(&mut self, learned: &BitrateLearned, start_bps: u32) {
        self.resumed = Some(learned.target);
        self.start_at(start_bps);
        self.last_decrease = self.last_decrease.max(learned.last_decrease);
        self.last_clamp = self.last_clamp.max(learned.last_clamp);
    }

    /// The non-key FEC parity ratio of the newest FEEDBACK (§7.2, floored by `Limits::fec_floor`),
    /// which sets how much of the wire-rate target goes to parity versus media.
    pub fn set_non_key_ratio(&mut self, ratio: f64) {
        self.non_key_ratio = ratio;
    }

    /// What a pace of `pace_bps` carries in the target's terms (the carry cap): the pace itself,
    /// since the target counts what goes on the wire ([`Self::encoder_bps`]).
    pub fn carry_bps(&self, pace_bps: u64) -> f64 {
        pace_bps as f64
    }

    /// What the encoder is given for a wire-rate target of `target` (§7.7): compensates for non-key
    /// FEC parity (`1 + r`) and per-datagram headers (`datagram / shard`, 48 bytes per datagram) so
    /// media + parity + headers stay within the target and the user's bitrate ceiling on the wire.
    fn encoder_bps(&self, target: f64) -> f64 {
        let datagram = self.datagram_size as f64;
        let shard = (self.datagram_size - OVERHEAD - SHARD_HEADER_LEN) as f64;
        let media = target * shard / ((1.0 + self.non_key_ratio) * datagram);
        media.max(f64::from(ENCODER_MIN_BPS))
    }

    pub fn target_bps(&self) -> u32 {
        self.target as u32
    }

    pub fn ceiling_bps(&self) -> u32 {
        self.ceiling
    }

    pub fn path_ceiling_bps(&self) -> u32 {
        self.path_max
    }

    /// `limited` ("Auto policy", Inputs): a decrease or a carry-cap clamp in the last QUALITY_LIMITED_WINDOW.
    pub fn is_limited(&self, now: i64) -> bool {
        now - self.last_decrease.max(self.last_clamp) < QUALITY_LIMITED_WINDOW
    }

    /// Jitter J: the 10 s spread of the queueing delay, as the newest delay sample computed it.
    pub fn jitter_us(&self) -> i64 {
        self.long_stats.map_or(0, |(_, _, jitter)| jitter)
    }

    pub fn is_constrained(&self, now: i64, pace_constrained_until: i64) -> bool {
        self.target < BITRATE_CONSTRAINED_BELOW as f64 || now < pace_constrained_until
    }

    pub fn max_qp(&self, now: i64, pace_constrained_until: i64) -> u8 {
        let path_capped = self.constrained_cap && self.is_constrained(now, pace_constrained_until);
        if self.key_qp_override || self.switch_qp_override || path_capped {
            self.max_qp_constrained
        } else {
            self.max_qp_free
        }
    }

    fn prune_media(&mut self, now: i64) {
        while self.media.front().is_some_and(|(at, _)| now - at > SECOND) {
            self.media.pop_front();
        }
    }

    fn prune_delivered(&mut self, now: i64) {
        while self
            .delivered
            .front()
            .is_some_and(|(at, _)| now - at > DELIVERED_WINDOW)
        {
            self.delivered.pop_front();
        }
    }

    pub fn on_media(&mut self, now: i64, bytes: usize) {
        self.media.push_back((now, bytes));
        self.prune_media(now);
    }

    /// Records wire bytes newly acknowledged by the viewer's FEEDBACK at `now`.
    pub fn on_delivered(&mut self, now: i64, bytes: u64) {
        if bytes == 0 {
            return;
        }
        self.delivered.push_back((now, bytes));
        self.prune_delivered(now);
    }

    /// Receiver-acked wire delivery rate over the rolling `DELIVERED_WINDOW`, once enough samples
    /// span at least `DELIVERED_MIN_SPAN` to smooth out single-frame arrival bursts.
    fn acked_delivery_bps(&mut self, now: i64) -> Option<f64> {
        self.prune_delivered(now);
        if self.delivered.len() < DELIVERED_MIN_SAMPLES {
            return None;
        }
        let first_at = self.delivered.front()?.0;
        let span = now - first_at;
        if span < DELIVERED_MIN_SPAN {
            return None;
        }
        // Exclude the earliest sample's bytes so the sum covers the `(first_at, now]` interval accurately.
        let bytes: u64 = self.delivered.iter().skip(1).map(|(_, b)| *b).sum();
        if bytes == 0 {
            return None;
        }
        Some(bytes as f64 * 8.0 * 1e6 / span as f64)
    }

    pub fn on_counts(&mut self, now: i64, frames_complete: u32, loss_events: u32) {
        self.frames.push_back((now, frames_complete, loss_events));
        while self.frames.len() > 2
            && (self.frames.len() > DELAY_SAMPLES_MAX
                || self
                    .frames
                    .front()
                    .is_some_and(|(at, _, _)| now - at > LOSS_WINDOW_MAX))
        {
            self.frames.pop_front();
        }
    }

    fn window_first(&self, span: i64) -> Option<&(i64, u32, u32)> {
        let last = self.frames.back()?;
        let len = self.frames.len();
        if len <= 2 {
            return self.frames.front();
        }
        let pos = self.frames.partition_point(|(at, _, _)| last.0 - at > span);
        self.frames.get(pos.min(len - 2))
    }

    /// Loss events above 1 % of frames over the last second (at >= 20 fps), or over a
    /// cadence-adaptive span up to `LOSS_WINDOW_MAX` (3 s) for low-fps streams (< 20 fps),
    /// provided a loss event arrived that no decrease has answered yet.
    fn is_lossy(&self) -> bool {
        let Some(last) = self.frames.back() else {
            return false;
        };
        if self
            .losses_answered
            .is_some_and(|answered| answered == last.2)
        {
            return false;
        }
        let counts = |first: &(i64, u32, u32)| {
            let losses = last.2.wrapping_sub(first.2);
            let frames = u64::from(last.1.wrapping_sub(first.1)) + u64::from(losses);
            (frames, losses)
        };
        let first_1s = self.window_first(SECOND).expect("non-empty");
        let (frames_1s, losses_1s) = counts(first_1s);
        if frames_1s >= LOSS_MIN_FRAMES {
            return losses_1s as f64 > 0.01 * frames_1s as f64;
        }
        let first = self.frames.front().expect("non-empty");
        let span = last.0.saturating_sub(first.0);
        let (frames, losses) = counts(first);
        let min_frames = if span >= 2 * SECOND {
            LOSS_MIN_FRAMES_LOW_FPS
        } else {
            LOSS_MIN_FRAMES
        };
        frames >= min_frames && losses as f64 > 0.01 * frames as f64
    }

    /// One delay sample per FEEDBACK with a new owd_frame_id; evaluates overuse (§7.7).
    pub fn on_delay(&mut self, now: i64, owd_us: i32) {
        self.unwrapped = match self.last_raw {
            Some(last) => self.unwrapped + owd_us.wrapping_sub(last) as i64,
            None => owd_us as i64,
        };
        self.last_raw = Some(owd_us);
        self.push_delay(now, self.unwrapped);
        let (_, p10, jitter) = self.long_stats(now);
        self.fill_queue_delays(now, OVERUSE_WINDOW);
        let overuse = self.scratch.len() >= 3
            && percentile(&mut self.scratch, 0.5).unwrap_or(0) - p10
                > QD_HIGH.max(jitter + jitter / 4);
        self.overuse_streak = if overuse { self.overuse_streak + 1 } else { 0 };
        self.has_unanswered_delay = true;
    }

    /// The queueing delay of the newest delay sample (§7.7: owd minus the minimum over DELAY_HISTORY), None when there
    /// is none or it is older than `max_age`.
    pub fn queue_delay_us(&self, now: i64, max_age: i64) -> Option<i64> {
        let (at, owd) = *self.owd.back()?;
        (now - at <= max_age).then(|| owd - self.base())
    }

    /// Adds a sample to the history and drops what is older than DELAY_HISTORY or beyond DELAY_SAMPLES_MAX,
    /// keeping the minimum's candidates: a sample leaves them once a later one is no higher, or with the history.
    fn push_delay(&mut self, now: i64, owd: i64) {
        let number = self.samples;
        self.samples += 1;
        self.owd.push_back((now, owd));
        while self.minimum.back().is_some_and(|(_, kept)| *kept >= owd) {
            self.minimum.pop_back();
        }
        self.minimum.push_back((number, owd));
        while self.owd.len() > DELAY_SAMPLES_MAX
            || self
                .owd
                .front()
                .is_some_and(|(at, _)| now - at > DELAY_HISTORY)
        {
            self.owd.pop_front();
        }
        let oldest = self.samples - self.owd.len() as u64;
        while self.minimum.front().is_some_and(|(kept, _)| *kept < oldest) {
            self.minimum.pop_front();
        }
        // Maintain O(1)-space 60 s baseline buckets (10 s each).
        match self.base_buckets.back_mut() {
            Some((start, min_owd)) if now - *start < BASE_BUCKET_SPAN => {
                *min_owd = (*min_owd).min(owd);
            }
            _ => {
                self.base_buckets.push_back((now, owd));
            }
        }
        while self.base_buckets.len() > 1
            && self
                .base_buckets
                .front()
                .is_some_and(|(start, _)| now - *start > BASE_HISTORY)
        {
            self.base_buckets.pop_front();
        }
    }

    /// The minimum of the long-horizon baseline (up to 60 s) and the 10 s history.
    fn base(&self) -> i64 {
        let short = self.minimum.front().map(|(_, owd)| *owd);
        let long = self.base_buckets.iter().map(|(_, owd)| *owd).min();
        match (short, long) {
            (Some(s), Some(l)) => s.min(l),
            (Some(s), None) => s,
            (None, Some(l)) => l,
            (None, None) => 0,
        }
    }

    /// Fills `self.scratch` with the queueing delays of the samples of the last `span`, newest first: the samples
    /// are in time order, so only the history's tail is read.
    fn fill_queue_delays(&mut self, now: i64, span: i64) {
        let base = self.base();
        self.scratch.clear();
        self.scratch.extend(
            self.owd
                .iter()
                .rev()
                .take_while(|(at, _)| now - at <= span)
                .map(|(_, owd)| owd - base),
        );
    }

    /// (computed at, p10 of qd over 10 s, jitter J = p90(|owd[i] - owd[i-1]|) over 5 s).
    /// Using short-lag inter-frame delay deltas keeps jitter accurate under random Wi-Fi spikes while
    /// preventing monotonic standing queues from inflating their own overuse threshold.
    fn long_stats(&mut self, now: i64) -> (i64, i64, i64) {
        if let Some(stats) = self
            .long_stats
            .filter(|(at, _, _)| now - at < LONG_STATS_REFRESH)
        {
            return stats;
        }
        self.fill_queue_delays(now, DELAY_HISTORY);
        let p10 = percentile(&mut self.scratch, 0.1).unwrap_or(0);
        // Measure short-lag jitter across ~50 ms (up to JITTER_DELTA_MAX_GAP) so FIFO-ordered
        // Wi-Fi jitter bursts (> 1 frame interval) are captured accurately without letting a
        // multi-second monotonic standing queue inflate its own overuse threshold.
        self.scratch.clear();
        let window_start = self
            .owd
            .iter()
            .position(|(at, _)| now - at <= JITTER_DELTA_WINDOW)
            .unwrap_or(self.owd.len());
        let mut prev_idx = window_start;
        for i in (window_start + 1)..self.owd.len() {
            let (at, owd) = self.owd[i];
            while prev_idx + 1 < i && at - self.owd[prev_idx + 1].0 >= 50 * MS {
                prev_idx += 1;
            }
            let (prev_at, prev_owd) = self.owd[prev_idx];
            if at - prev_at <= JITTER_DELTA_MAX_GAP {
                self.scratch.push((owd - prev_owd).abs());
            }
        }
        let jitter = percentile(&mut self.scratch, 0.9).unwrap_or(0);
        let stats = (now, p10, jitter);
        self.long_stats = Some(stats);
        stats
    }

    /// RFC 9331 L4S / Prague ECN response: accumulates `d_ect1` and `d_ce` across an RTT window,
    /// updates EWMA `alpha` with gain `g = 1/16`, and when CE occurred reduces `target` at most
    /// once per RTT window by `target * (1 - alpha / 2).max(DECREASE_FACTOR)`.
    pub fn on_ecn(&mut self, now: i64, srtt_us: u32, d_ect1: u16, d_ce: u16) -> EcnReaction {
        self.ecn_ect1_window = self.ecn_ect1_window.saturating_add(u64::from(d_ect1));
        self.ecn_ce_window = self.ecn_ce_window.saturating_add(u64::from(d_ce));
        let total = self.ecn_ect1_window.saturating_add(self.ecn_ce_window);
        if total == 0 {
            return EcnReaction {
                window_closed: false,
                window_had_ce: false,
                decreased: false,
                alpha: self.ecn_alpha,
            };
        }
        let rtt_us = if srtt_us > 0 {
            i64::from(srtt_us).max(ECN_MIN_RTT_US)
        } else {
            ECN_DEFAULT_RTT_US
        };
        if now.saturating_sub(self.ecn_window_start) < rtt_us {
            return EcnReaction {
                window_closed: false,
                window_had_ce: false,
                decreased: false,
                alpha: self.ecn_alpha,
            };
        }
        let ce = self.ecn_ce_window;
        let f = ce as f64 / total as f64;
        self.ecn_alpha = ((1.0 - ECN_PRAGUE_G) * self.ecn_alpha + ECN_PRAGUE_G * f).clamp(0.0, 1.0);
        self.ecn_window_start = now;
        self.ecn_ect1_window = 0;
        self.ecn_ce_window = 0;
        let window_had_ce = ce > 0;
        let mut decreased = false;
        if window_had_ce && now.saturating_sub(self.last_ecn_decrease) >= rtt_us {
            let factor = (1.0 - self.ecn_alpha / 2.0).max(DECREASE_FACTOR);
            let before = self.target;
            self.target = (self.target * factor).max(self.floor as f64);
            self.last_ecn_decrease = now;
            self.last_decrease = self.last_decrease.max(now);
            decreased = self.target < before;
        }
        EcnReaction {
            window_closed: true,
            window_had_ce,
            decreased,
            alpha: self.ecn_alpha,
        }
    }

    /// Applies the decrease and increase rules, then caps the target at `carry_bps`, what the pace carries on the
    /// wire; returns (bps, max_qp) when SetBitrate is due.
    pub fn evaluate(
        &mut self,
        now: i64,
        pre_fec_loss: f64,
        pace_constrained_until: i64,
        carry_bps: f64,
    ) -> Option<(u32, u8)> {
        let is_lossy = self.is_lossy();
        let is_overused = self.overuse_streak >= OVERUSE_EVALUATIONS && self.has_unanswered_delay;
        if (is_overused || is_lossy) && now - self.last_decrease >= DECREASE_SPACING {
            let mut next_target = self.target * DECREASE_FACTOR;
            if is_overused && !self.is_application_limited(now) {
                // On sustained delay overuse during sudden bandwidth collapse (e.g. 25 -> 2 Mbps),
                // converge toward `0.85 * acked_delivery_rate` instead of taking 16+ slow 0.85x steps.
                // Guard strictly with `!is_application_limited()` so idle/still screens keep normal
                // multiplicative backoff instead of crashing target to the floor on transient delay.
                if let Some(acked_bps) = self.acked_delivery_bps(now) {
                    next_target = next_target.min(acked_bps * DECREASE_FACTOR);
                }
            }
            self.target = next_target.max(self.floor as f64);
            self.last_decrease = now;
            self.has_unanswered_delay = false;
            if is_lossy {
                self.losses_answered = self.frames.back().map(|(_, _, losses)| *losses);
            }
        } else if let Some(cap) = self.increase_cap(now, pre_fec_loss, carry_bps) {
            self.target = (self.target * INCREASE_FACTOR).min(cap);
            self.last_increase = now;
        }
        // Pacing below the link removes the network queue, and with it the delay signal: without this cap the
        // target would climb past what the pace can send and the encoder's frames would wait at the host.
        // Refresh `last_clamp` while pinned at `carry_bps` below `ceiling`, not only on strict `<`, so a lossy
        // or application-limited session where `may_increase` stays false does not lose `is_limited` after 3 s.
        if carry_bps < self.target
            || (carry_bps <= self.target && carry_bps < f64::from(self.ceiling))
        {
            self.last_clamp = now;
        }
        self.target = self.target.min(carry_bps).max(self.floor as f64);
        self.emission(now, pace_constrained_until)
    }

    /// Returns the upper bound to increase `target` toward when an increase is allowed, or `None`.
    /// Under active load, climbs up to `ceiling` every 500 ms. When application-limited (e.g., still
    /// text after a transient dip), allows gentle recovery (1.08×/s) up to `min(BITRATE_START, 0.75 * carry, ceiling)`
    /// once the path has been lossless, unqueued, and decrease-free for 3 s so text exits constrained QP.
    fn increase_cap(&mut self, now: i64, pre_fec_loss: f64, carry_bps: f64) -> Option<f64> {
        let app_limited = self.is_application_limited(now);
        let (min_increase_gap, min_decrease_gap, max_loss, cap) = if app_limited {
            let cap = f64::from(BITRATE_START)
                .min(carry_bps * 0.75)
                .min(f64::from(self.ceiling));
            (
                APP_LIMITED_INCREASE_SPACING,
                APP_LIMITED_DECREASE_HOLD,
                0.0,
                cap,
            )
        } else {
            (INCREASE_SPACING, SECOND, 0.005, f64::from(self.ceiling))
        };
        if now - self.last_increase < min_increase_gap
            || now - self.last_decrease < min_decrease_gap
        {
            return None;
        }
        if (app_limited && pre_fec_loss > 0.0)
            || (!app_limited && pre_fec_loss >= max_loss)
            || self.target >= cap
        {
            return None;
        }
        if app_limited
            && !self
                .queue_delay_us(now, QUIET_DELAY_AGE)
                .is_some_and(|qd| qd <= QD_LOW)
        {
            return None;
        }
        let (_, p10, jitter) = self.long_stats(now);
        self.fill_queue_delays(now, UNDERUSE_WINDOW);
        let p90 = percentile(&mut self.scratch, 0.9)?;
        (p90 - p10 <= QD_LOW.max(jitter)).then_some(cap)
    }

    /// The media sent over the last second was below half of what the encoder is given for the wire target
    /// ([`Self::encoder_bps`]).
    fn is_application_limited(&mut self, now: i64) -> bool {
        self.prune_media(now);
        let media_bps = self
            .media
            .iter()
            .map(|(_, bytes)| *bytes as f64)
            .sum::<f64>()
            * 8.0;
        media_bps < self.encoder_bps(self.target) / 2.0
    }

    /// SetBitrate with the encoder's rate for the target ([`Self::encoder_bps`]) when that moved ≥ 5 % from the last
    /// emitted value, max_qp changed, or the last emitted value is above what the ceiling now allows.
    pub fn emission(&mut self, now: i64, pace_constrained_until: i64) -> Option<(u32, u8)> {
        let bps = self.encoder_bps(self.target) as u32;
        let allowed = self.encoder_bps(f64::from(self.ceiling)) as u32;
        let max_qp = self.max_qp(now, pace_constrained_until);
        let due = match self.last_emitted {
            None => true,
            Some((last_bps, last_qp)) => {
                last_qp != max_qp
                    || last_bps > allowed
                    || (bps as f64 - last_bps as f64).abs() >= SET_BITRATE_STEP * last_bps as f64
            }
        };
        if due {
            self.last_emitted = Some((bps, max_qp));
            Some((bps, max_qp))
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rng::Rng;

    fn feed(bitrate: &mut Bitrate, now: i64, owd: i32) -> Option<(u32, u8)> {
        bitrate.on_delay(now, owd);
        bitrate.on_media(now, (bitrate.target / 8.0 / 60.0) as usize);
        bitrate.evaluate(now, 0.0, i64::MIN, f64::INFINITY)
    }

    /// What the controller decided at each FEEDBACK of `honest_session`, folded with FNV-1a: its emissions, its
    /// target, the queueing delay the pacer reads and the jitter. `decreases` and `increases` count the target's
    /// moves.
    struct Decisions {
        digest: u64,
        decreases: u32,
        increases: u32,
    }

    impl Decisions {
        fn fold(&mut self, value: i64) {
            for byte in value.to_le_bytes() {
                self.digest = (self.digest ^ u64::from(byte)).wrapping_mul(0x100_0000_01b3);
            }
        }
    }

    /// The path delay of an honest session at `at`: a clean path, a standing queue at 8-10 s, a lower base at
    /// 20 s that leaves the 10 s minimum at 43 s, and delay spikes at 25-27 s.
    fn honest_delay(rng: &mut Rng, at: i64) -> i32 {
        let base = match at {
            _ if at >= 33 * SECOND => 6_000,
            _ if at >= 20 * SECOND => 1_000,
            _ => 4_000,
        };
        let mut delay = base + rng.below(1_500) as i64;
        if (8 * SECOND..10 * SECOND).contains(&at) {
            delay += 30_000.min((at - 8 * SECOND) / 40);
        }
        if (25 * SECOND..27 * SECOND).contains(&at) && rng.below(7) == 0 {
            delay += rng.below(40_000) as i64;
        }
        delay as i32
    }

    /// One delay sample per frame at `fps` for 45 s, in order, as an honest viewer reports them (`honest_delay`),
    /// on a clock offset near i32::MAX that no sample reaches, with a loss burst at 15 s and a pace below the
    /// target at 36-38 s.
    fn honest_session(fps: i64) -> Decisions {
        let mut rng = Rng::new(0x707 + fps as u64);
        let mut bitrate = Bitrate::new(1400, VideoCodec::H264);
        let mut decisions = Decisions {
            digest: 0xcbf2_9ce4_8422_2325,
            decreases: 0,
            increases: 0,
        };
        let (mut frames, mut losses) = (0u32, 0u32);
        let offset = i32::MAX - 20_000_000;
        let mut now = 0;
        while now < 45 * SECOND {
            now += SECOND / fps;
            let is_lossy = (15 * SECOND..16 * SECOND).contains(&now);
            frames += 1;
            losses += u32::from(is_lossy && frames % 10 == 0);
            let carry = if (36 * SECOND..38 * SECOND).contains(&now) {
                20e6
            } else {
                f64::INFINITY
            };
            let before = bitrate.target_bps();
            bitrate.on_counts(now, frames, losses);
            bitrate.on_delay(now, offset.wrapping_add(honest_delay(&mut rng, now)));
            bitrate.on_media(now, (bitrate.target / 8.0 / fps as f64) as usize);
            let loss = if is_lossy { 0.01 } else { 0.0 };
            let emitted = bitrate.evaluate(now, loss, i64::MIN, carry);
            let after = bitrate.target_bps();
            decisions.decreases += u32::from(after < before);
            decisions.increases += u32::from(after > before);
            let (bps, qp) = emitted.map_or((-1, -1), |(bps, qp)| (i64::from(bps), i64::from(qp)));
            decisions.fold(bps);
            decisions.fold(qp);
            decisions.fold(i64::from(after));
            decisions.fold(bitrate.queue_delay_us(now, QUIET_DELAY_AGE).unwrap_or(-1));
            decisions.fold(bitrate.jitter_us());
            decisions.fold(i64::from(bitrate.is_limited(now)));
        }
        decisions
    }

    /// §7.7 for an honest viewer: the bounded delay history decides as the rule did when it scanned all of the last
    /// 10 s on every sample, at 60 and 240 frames a second. The digests were recorded from that code; a deliberate
    /// change to the rule's decisions records them again, a change to how it keeps its history must not.
    #[test]
    fn honest_delay_samples_give_the_decisions_of_the_full_history() {
        for (fps, digest) in [(60, 1925725042399408534u64), (240, 14719724419874725155)] {
            let decisions = honest_session(fps);
            let (decreases, increases) = (decisions.decreases, decisions.increases);
            assert!(
                decreases > 0 && increases > 0,
                "{fps} fps: the target moves"
            );
            assert_eq!(
                decisions.digest, digest,
                "{fps} fps: {decreases} decreases, {increases} increases"
            );
        }
    }

    /// §7.7: a viewer that names a new frame in every FEEDBACK, far more often than frames are sent, leaves at
    /// most DELAY_SAMPLES_MAX delay samples to read, however many of them fall in the last 10 s.
    #[test]
    fn a_flood_of_delay_samples_keeps_a_bounded_history() {
        let mut bitrate = Bitrate::new(1400, VideoCodec::H264);
        for sample in 0..50_000 {
            feed(
                &mut bitrate,
                sample * 100,
                3_000 + (sample % 7) as i32 * 1_000,
            );
        }
        assert_eq!(bitrate.owd.len(), DELAY_SAMPLES_MAX);
    }

    /// §7.7: whether a bottleneck cut constrains the path (max_qp 44) depends on the pace after the cut alone, the
    /// same at the start target and at the most a LAN ceiling is raised to.
    #[test]
    fn the_constrained_state_after_a_cut_does_not_depend_on_the_target() {
        use super::super::pacer::{Pacer, PathState, SpreadSample};
        for target in [BITRATE_START, BITRATE_CEILING_MAX_LAN] {
            // A 200 Mbps bottleneck leaves the pace at 180 Mbps, a 100 Mbps one at 90 Mbps.
            for (link_bps, constrained) in [(200_000_000u64, false), (100_000_000, true)] {
                let mut bitrate = Bitrate::new(1400, VideoCodec::H264);
                bitrate.target = target as f64;
                let mut pacer = Pacer::new(0, 1400);
                let bits = 199 * 1400 * 8u64;
                let sample = SpreadSample {
                    shards: 200,
                    recv_spread_us: (bits * 1_000_000 / link_bps) as u32,
                    send_spread_us: (bits * 1_000_000 / 400_000_000) as u32,
                };
                for step in 0..3 {
                    pacer.on_sample(step * 10_000, sample, PathState::Unsettled);
                }
                assert!(
                    pacer.pace_bps < PACE_START,
                    "target {target}, link {link_bps}: cut"
                );
                assert_eq!(
                    bitrate.is_constrained(30_000, pacer.constrained_until),
                    constrained,
                    "target {target}, link {link_bps}, pace {}",
                    pacer.pace_bps
                );
                let max_qp = if constrained {
                    MAX_QP_CONSTRAINED
                } else {
                    MAX_QP
                };
                assert_eq!(bitrate.max_qp(30_000, pacer.constrained_until), max_qp);
            }
        }
    }

    #[test]
    fn first_emission_is_the_start_rate() {
        let mut bitrate = Bitrate::new(1400, VideoCodec::H264);
        let expected = bitrate.encoder_bps(f64::from(BITRATE_START)) as u32;
        assert_eq!(bitrate.emission(0, i64::MIN), Some((expected, 36)));
        assert_eq!(bitrate.emission(1, i64::MIN), None);
        assert_eq!(
            bitrate.emission(1, 100),
            Some((expected, 44)),
            "constrained by a pace cut"
        );
    }

    #[test]
    fn standing_queue_decreases_the_target() {
        let mut bitrate = Bitrate::new(1400, VideoCodec::H264);
        bitrate.emission(0, i64::MIN);
        let mut now = 0;
        for _ in 0..600 {
            now += 16_667;
            feed(&mut bitrate, now, 1000);
        }
        let before = bitrate.target_bps();
        for step in 0..60 {
            now += 16_667;
            feed(&mut bitrate, now, 1000 + 30_000.min(step * 2000));
        }
        assert!(
            bitrate.target_bps() < before,
            "{} < {before}",
            bitrate.target_bps()
        );
    }

    #[test]
    fn wifi_jitter_without_loss_causes_no_downward_drift() {
        let mut rng = Rng::from_env("wifi_jitter_without_loss_causes_no_downward_drift");
        let mut bitrate = Bitrate::new(1400, VideoCodec::H264);
        let start = bitrate.target_bps();
        let mut now = 0;
        for _ in 0..(60 * 60) {
            now += 16_667;
            // queueing delay p90 about 40 ms: exponential with mean 17 ms.
            let jitter = (-rng.unit().max(1e-9).ln() * 17_000.0) as i32;
            feed(&mut bitrate, now, 5_000 + jitter);
        }
        assert!(
            bitrate.target_bps() >= start,
            "{} >= {start}",
            bitrate.target_bps()
        );
    }

    #[test]
    fn random_loss_without_overuse_never_lowers_the_bitrate() {
        let mut bitrate = Bitrate::new(1400, VideoCodec::H264);
        let start = bitrate.target_bps();
        let mut now = 0;
        for frame in 0..3600u32 {
            now += 16_667;
            bitrate.on_delay(now, 2000);
            bitrate.on_media(now, 60_000);
            bitrate.on_counts(now, frame, 0);
            bitrate.evaluate(now, 0.05, i64::MIN, f64::INFINITY);
        }
        assert!(bitrate.target_bps() >= start);
    }

    #[test]
    fn loss_events_above_one_percent_decrease() {
        let mut bitrate = Bitrate::new(1200, VideoCodec::H264);
        let mut now = 0;
        for frame in 0..120u32 {
            now += 16_667;
            bitrate.on_counts(now, frame, frame / 10);
            bitrate.evaluate(now, 0.0, i64::MIN, f64::INFINITY);
        }
        assert!(bitrate.target_bps() < BITRATE_START);
    }

    /// The target never exceeds what the pace carries with its parity: increases stop there, and a lower pace
    /// clamps the target at once.
    #[test]
    fn the_target_never_exceeds_what_the_pace_carries() {
        let mut bitrate = Bitrate::new(1400, VideoCodec::H264);
        let mut now = 0;
        for _ in 0..(20 * 60) {
            now += 16_667;
            bitrate.on_delay(now, 3000);
            bitrate.on_media(now, (bitrate.target / 8.0 / 60.0) as usize);
            bitrate.evaluate(now, 0.0, i64::MIN, 36_000_000.0);
            assert!(bitrate.target_bps() <= 36_000_000);
        }
        assert!(
            bitrate.target_bps() > 30_000_000,
            "grows up to the carry: {}",
            bitrate.target_bps()
        );
        now += 16_667;
        bitrate.on_delay(now, 3000);
        bitrate.evaluate(now, 0.0, i64::MIN, 18_000_000.0);
        assert_eq!(
            bitrate.target_bps(),
            18_000_000,
            "a lower pace clamps at once"
        );
    }

    /// One loss event is one decrease, not one per evaluation while it stays in the one-second window.
    #[test]
    fn one_loss_event_decreases_once() {
        let mut bitrate = Bitrate::new(1400, VideoCodec::H264);
        let mut now = 0;
        for frame in 0..120u32 {
            now += 16_667;
            bitrate.on_counts(now, frame, u32::from(frame >= 30));
            bitrate.evaluate(now, 0.0, i64::MIN, f64::INFINITY);
        }
        let once = (BITRATE_START as f64 * DECREASE_FACTOR) as u32;
        assert_eq!(bitrate.target_bps(), once);
    }

    /// Issue #166, the owner's decision: a session nobody set a ceiling for climbs to 50 Mbps and stops there,
    /// at 1400-byte datagrams as at 1200, so the address family a session picked no longer decides its ceiling.
    #[test]
    fn a_clean_path_climbs_to_fifty_megabits_at_either_datagram_size() {
        for datagram_size in [1400, 1200] {
            let mut bitrate = Bitrate::new(datagram_size, VideoCodec::H264);
            let mut now = 0;
            while now < 30 * SECOND {
                now += 16_667;
                feed(&mut bitrate, now, 3000);
            }
            assert_eq!(bitrate.target_bps(), 50_000_000, "{datagram_size} bytes");
            assert_eq!(bitrate.ceiling_bps(), 50_000_000, "{datagram_size} bytes");
        }
    }

    /// What a path carries is the lower of what its datagram size carries and what its codec's encoder takes:
    /// all hardware codecs are held to BITRATE_CEILING_MAX_ENCODER (200 Mbps).
    #[test]
    fn a_path_carries_the_lower_of_its_datagram_size_and_its_codec() {
        use crate::codec::VideoCodec::{Av1, Hevc, H264};
        let cases = [
            (1400, H264, 200_000_000),
            (1400, Hevc, 200_000_000),
            (1400, Av1, 200_000_000),
            (1200, H264, 200_000_000),
            (1200, Hevc, 200_000_000),
            (1200, Av1, 200_000_000),
        ];
        for (datagram_size, codec, carried) in cases {
            let bitrate = Bitrate::new(datagram_size, codec);
            assert_eq!(
                bitrate.path_ceiling_bps(),
                carried,
                "{datagram_size} {codec:?}"
            );
            assert_eq!(
                bitrate.ceiling_bps(),
                BITRATE_CEILING,
                "{datagram_size} {codec:?}"
            );
        }
    }

    fn raised(ceiling_raise: Option<u32>) -> Limits {
        Limits {
            ceiling_raise,
            ..Limits::STEP1
        }
    }

    /// A new attempt starts at half its ceiling where that is above the start rate on a local network's datagrams,
    /// so a raised ceiling is climbed from there rather than from 25 Mbps; a lower target the last attempt on the
    /// path learned still holds, and 1200-byte datagrams start at BITRATE_START.
    #[test]
    fn a_raised_ceiling_starts_at_half_of_it_on_a_local_path() {
        use crate::codec::VideoCodec::{Av1, Hevc, H264};
        let cases = [
            ((1400, H264, Some(1_000_000_000)), 100_000_000),
            ((1400, Hevc, Some(80_000_000)), 40_000_000),
            ((1400, Av1, None), BITRATE_START),
            ((1400, H264, Some(30_000_000)), BITRATE_START),
            ((1200, H264, Some(200_000_000)), BITRATE_START),
            ((1200, Hevc, Some(200_000_000)), BITRATE_START),
            ((1200, Av1, Some(200_000_000)), BITRATE_START),
        ];
        for (case, start) in cases {
            let (datagram_size, codec, ceiling_raise) = case;
            let mut bitrate = Bitrate::new(datagram_size, codec);
            bitrate.set_limits(&raised(ceiling_raise));
            bitrate.start_at(BITRATE_START);
            assert_eq!(bitrate.target_bps(), start, "{case:?}");
        }
        let mut learned = Bitrate::new(1400, Hevc);
        learned.set_limits(&raised(Some(200_000_000)));
        learned.target = 60_000_000.0;
        let mut next = Bitrate::new(1400, Hevc);
        next.set_limits(&raised(Some(200_000_000)));
        next.resume(&learned.learned(), BITRATE_START);
        assert_eq!(next.target_bps(), 60_000_000, "what the path learned holds");
    }

    /// Unified wire-rate ceiling accounting for H.264, HEVC and AV1: at every datagram size, user ceiling, and
    /// FEC loss level, the encoder media rate multiplied by `(1 + non_key_ratio) * datagram / shard` never exceeds
    /// the wire ceiling (or carry cap).
    #[test]
    fn the_bitrate_ceiling_holds_on_the_wire_for_every_codec() {
        use crate::codec::VideoCodec::{Av1, Hevc, H264};
        for codec in [H264, Hevc, Av1] {
            for datagram_size in [1400, 1200] {
                let shard = (datagram_size - OVERHEAD - SHARD_HEADER_LEN) as f64;
                for asked in [2_000_000, 8_000_000, 25_000_000, 50_000_000, 200_000_000] {
                    for p_level in [0.0, 0.005, 0.02, 0.05] {
                        let ratio = frame_ratio(p_level, false, 1);
                        let mut bitrate = Bitrate::new(datagram_size, codec);
                        let limits = Limits {
                            bitrate_floor: QUALITY_BITRATE_FLOOR,
                            ..raised(Some(asked))
                        };
                        bitrate.set_limits(&limits);
                        bitrate.set_non_key_ratio(ratio);
                        let ceiling = f64::from(bitrate.ceiling_bps());
                        bitrate.target = ceiling;
                        bitrate.last_emitted = None;
                        let (bps, _) = bitrate
                            .evaluate(SECOND, 0.0, i64::MIN, f64::INFINITY)
                            .expect("the first evaluation emits");
                        let wire = f64::from(bps) * (1.0 + ratio) * datagram_size as f64 / shard;
                        assert!(
                            wire <= ceiling + 1.0,
                            "{codec:?} d={datagram_size} asked={asked} p={p_level}: wire {wire} > {ceiling}"
                        );
                        assert!(
                            wire >= 0.99 * ceiling,
                            "{codec:?} d={datagram_size} asked={asked} p={p_level}: wire {wire} underuses {ceiling}"
                        );
                    }
                }
            }
        }
    }

    /// A ceiling lowered by less than SetBitrate's 5 % step still reaches the encoder: the target is held under it
    /// at once, and an encoder left at the last rate emitted would go on filling the old ceiling.
    #[test]
    fn a_ceiling_lowered_a_little_reaches_the_encoder() {
        for codec in [VideoCodec::H264, VideoCodec::Hevc, VideoCodec::Av1] {
            let mut bitrate = Bitrate::new(1400, codec);
            bitrate.set_limits(&raised(Some(200_000_000)));
            bitrate.target = 200_000_000.0;
            let (before, _) = bitrate.emission(0, i64::MIN).expect("the first emission");
            bitrate.set_limits(&raised(Some(196_000_000)));
            let lowered = bitrate.emission(1, i64::MIN);
            assert!(
                lowered.is_some_and(|(after, _)| after < before),
                "{codec:?}: {before} then {lowered:?}"
            );
        }
    }

    #[test]
    fn increase_from_floor_reaches_start_in_about_twelve_seconds() {
        let mut bitrate = Bitrate::new(1400, VideoCodec::H264);
        bitrate.target = BITRATE_FLOOR as f64;
        let mut now = 0;
        let mut reached = None;
        while now < 30 * SECOND {
            now += 16_667;
            feed(&mut bitrate, now, 3000);
            if reached.is_none() && bitrate.target_bps() >= BITRATE_START {
                reached = Some(now);
            }
        }
        let reached = reached.expect("reaches the start rate");
        assert!((10 * SECOND..=14 * SECOND).contains(&reached), "{reached}");
        assert!(bitrate.max_qp(now, i64::MIN) == MAX_QP);
        bitrate.target = 7_000_000.0;
        assert_eq!(
            bitrate.max_qp(now, i64::MIN),
            MAX_QP_CONSTRAINED,
            "below 8 Mbps is constrained"
        );
    }

    /// Issue #814: once the pacer clamps the target to `carry_bps` below the ceiling, `is_limited` must stay
    /// true past `QUALITY_CLAMP_HOLD` even while `pre_fec_loss >= 0.005` or low media activity keeps `target`
    /// from climbing above `carry_bps`.
    #[test]
    fn a_clamped_target_stays_limited_while_loss_or_low_media_prevents_climb() {
        let mut bitrate = Bitrate::new(1400, VideoCodec::H264);
        let carry = 8_000_000.0;
        let mut now = 0;
        // First evaluation clamps from 25 Mbps down to 8 Mbps.
        bitrate.on_delay(now, 5_000);
        bitrate.evaluate(now, 0.01, i64::MIN, carry);
        assert!(bitrate.is_limited(now));
        // Advance past QUALITY_CLAMP_HOLD (3 s) with pre_fec_loss >= 0.005 so may_increase stays false
        // and target remains equal to carry.
        for _ in 0..40 {
            now += 100 * MS;
            bitrate.on_delay(now, 5_000);
            bitrate.evaluate(now, 0.01, i64::MIN, carry);
        }
        assert!(
            bitrate.is_limited(now),
            "still pinned at carry ({carry}) below ceiling after 4 s"
        );
        // Once carry opens up above the target, the clamp expires after QUALITY_CLAMP_HOLD.
        for _ in 0..35 {
            now += 100 * MS;
            bitrate.on_delay(now, 5_000);
            bitrate.evaluate(now, 0.01, i64::MIN, 50_000_000.0);
        }
        assert!(
            !bitrate.is_limited(now),
            "clamp clears once carry rises above target"
        );
    }

    /// RFC 9331 L4S/Prague ECN response: light CE produces a small proportional reduction once per
    /// RTT window, repeated feedback inside the same RTT window does not double-reduce, and severe
    /// 100% CE clamps each RTT reduction at `DECREASE_FACTOR` (0.85).
    #[test]
    fn ecn_prague_proportional_reduction_vs_severe_ce() {
        let rtt = 20_000u32;
        // Light CE (10%): gentle reduction, once per RTT window.
        let mut light = Bitrate::new(1400, VideoCodec::H264);
        let start = light.target_bps();
        let first = light.on_ecn(100_000, rtt, 90, 10);
        assert!(first.window_closed && first.window_had_ce && first.decreased);
        let expected_alpha = 0.10 * (1.0 / 16.0);
        assert!((first.alpha - expected_alpha).abs() < 1e-12);
        let after_first = light.target_bps();
        assert!(after_first < start, "light CE reduces gently");
        assert!(
            after_first > (f64::from(start) * 0.99) as u32,
            "light CE must not jump down like a 15% loss cliff: {after_first}"
        );
        // Same RTT window (5 ms later): accumulates 5 CE without reducing again.
        let mid = light.on_ecn(105_000, rtt, 45, 5);
        assert!(!mid.window_closed && !mid.decreased);
        assert_eq!(light.target_bps(), after_first);
        // Next RTT boundary closes the window containing `mid`'s 5 CE marks and reduces once.
        let second = light.on_ecn(120_000, rtt, 100, 0);
        assert!(second.window_closed && second.window_had_ce && second.decreased);
        // A subsequent clean RTT window decays alpha and does not reduce target.
        let before_clean = light.target_bps();
        let truly_clean = light.on_ecn(140_000, rtt, 100, 0);
        assert!(truly_clean.window_closed && !truly_clean.window_had_ce && !truly_clean.decreased);
        assert!(truly_clean.alpha < second.alpha);
        assert_eq!(light.target_bps(), before_clean);

        // Severe CE (100% CE over many RTTs): alpha rises past 0.30, each step is floored at DECREASE_FACTOR.
        let mut severe = Bitrate::new(1400, VideoCodec::H264);
        severe.ceiling = 200_000_000;
        severe.target = 200_000_000.0;
        let mut now = 100_000i64;
        for _ in 0..30 {
            let before = severe.target;
            let reaction = severe.on_ecn(now, rtt, 0, 100);
            assert!(reaction.window_closed && reaction.window_had_ce);
            if before > f64::from(severe.floor) {
                assert!(
                    severe.target >= (before * DECREASE_FACTOR - 1.0).max(f64::from(severe.floor)),
                    "step must never cut harder than DECREASE_FACTOR: before={before} after={}",
                    severe.target
                );
            }
            now += i64::from(rtt);
        }
        assert!(
            severe.ecn_alpha > 0.80,
            "alpha climbs under sustained 100% CE: {}",
            severe.ecn_alpha
        );
        assert!(severe.target_bps() < 50_000_000);
    }

    /// Standing-queue ramp (0 -> 80 ms monotonically over 2 s): short-lag inter-frame jitter
    /// stays small (~1.3 ms/frame) instead of inflating to `p90 - p10` (~64 ms), so delay overuse
    /// triggers and reduces bitrate cleanly.
    #[test]
    fn standing_queue_ramp_decreases_bitrate_without_self_poisoning_jitter() {
        let mut bitrate = Bitrate::new(1200, VideoCodec::H264);
        let start = bitrate.target_bps();
        // Establish clean 10 ms baseline for 1 s, then ramp queue monotonically +80 ms over 2 s.
        let mut now = 0i64;
        for step in 0..90 {
            now += 33_333;
            let extra = if step < 30 { 0 } else { (step - 30) * 1_350 };
            bitrate.on_delay(now, 10_000 + extra);
            bitrate.on_media(now, 40_000);
            bitrate.evaluate(now, 0.0, i64::MIN, f64::INFINITY);
        }
        assert!(
            bitrate.jitter_us() < 5_000,
            "inter-frame delta jitter must not inflate from monotonic ramp: {}",
            bitrate.jitter_us()
        );
        assert!(
            bitrate.target_bps() < start,
            "standing queue ramp must decrease bitrate: before={start} after={}",
            bitrate.target_bps()
        );
    }

    /// App-limited gentle recovery: on a static/low-motion screen after bitrate was pushed into
    /// `MAX_QP_CONSTRAINED`, clean unqueued frames still let target recover gently after 3 s
    /// decrease-free, capped at `min(BITRATE_START, 0.75 * carry_bps)`.
    #[test]
    fn application_limited_clean_path_recovers_bitrate_gently() {
        let mut bitrate = Bitrate::new(1200, VideoCodec::H264);
        bitrate.target = 3_000_000.0;
        bitrate.last_decrease = 0;
        let carry = 20_000_000.0; // 0.75 * carry = 15 Mbps < BITRATE_START (25 Mbps)
                                  // Drive 10 s of static low-motion screen (~500 kbps media, well below 0.5 * target) on clean path.
        let mut now = 0i64;
        for _ in 0..300 {
            now += 33_333;
            bitrate.on_delay(now, 10_000);
            bitrate.on_media(now, 2_000);
            bitrate.evaluate(now, 0.0, i64::MIN, carry);
        }
        assert!(
            bitrate.target_bps() > 4_000_000,
            "app-limited clean path should gently recover target: {}",
            bitrate.target_bps()
        );
        assert!(
            bitrate.target_bps() <= 15_000_000,
            "app-limited recovery must stay capped at 0.75 * carry_bps: {}",
            bitrate.target_bps()
        );
    }

    /// Sudden bandwidth collapse (25 Mbps -> 2 Mbps) with sustained delay overuse converges to
    /// `<= 0.85 * acked_delivery_rate` within 1–2 overuse evaluations (~350 ms) instead of taking
    /// ~2.4 s of slow 0.85x multiplicative steps.
    #[test]
    fn sustained_delay_overuse_converges_fast_to_acked_delivery_rate() {
        let mut bitrate = Bitrate::new(1200, VideoCodec::H264);
        bitrate.floor = QUALITY_BITRATE_FLOOR;
        let mut now = 0i64;
        // 300 ms baseline at 25 Mbps (10 ms OWD), then sudden collapse to 2 Mbps delivery with rising queue.
        for _ in 0..10 {
            now += 33_333;
            bitrate.on_delay(now, 10_000);
            bitrate.on_media(now, 100_000);
            bitrate.on_delivered(now, 100_000);
            bitrate.evaluate(now, 0.0, i64::MIN, f64::INFINITY);
        }
        let collapse_at = now;
        for step in 1..=12 {
            now += 33_333;
            // Queue grows 15 ms per frame while only ~2 Mbps (~8.3 KB/frame at 30 fps) gets delivered.
            bitrate.on_delay(now, 10_000 + step * 15_000);
            bitrate.on_media(now, 80_000);
            bitrate.on_delivered(now, 8_333);
            bitrate.evaluate(now, 0.0, i64::MIN, f64::INFINITY);
        }
        assert!(
            now - collapse_at <= 450 * MS,
            "collapse window should be <= 450 ms"
        );
        assert!(
            bitrate.target_bps() <= 3_500_000,
            "expected fast convergence toward 0.85 * 2 Mbps on sudden collapse, got {} bps",
            bitrate.target_bps()
        );
    }

    /// H13: stale `media` and `delivered` entries older than their rolling windows must be pruned
    /// on `now` before computing `is_application_limited()` and `acked_delivery_bps()`, so idle
    /// pauses or stalls never stretch `span` into a false bitrate collapse to the floor.
    #[test]
    fn stale_media_and_delivered_entries_prune_on_now_after_idle_or_stall() {
        let mut bitrate = Bitrate::new(1200, VideoCodec::H264);
        bitrate.floor = QUALITY_BITRATE_FLOOR;
        let mut now = 0i64;
        // 300 ms active burst fills both `media` (> 0.5 * encoder_bps(25 Mbps)) and `delivered`.
        for _ in 0..10 {
            now += 33_333;
            bitrate.on_delay(now, 10_000);
            bitrate.on_media(now, 250_000);
            bitrate.on_delivered(now, 100_000);
            bitrate.evaluate(now, 0.0, i64::MIN, f64::INFINITY);
        }
        assert!(!bitrate.is_application_limited(now));
        assert!(bitrate.acked_delivery_bps(now).is_some());

        // 3 s idle gap with no new media or delivered bytes: both queues must prune to empty,
        // keeping `is_application_limited(now) == true` and `acked_delivery_bps(now) == None`.
        let after_idle = now + 3 * SECOND;
        assert!(
            bitrate.is_application_limited(after_idle),
            "stale media older than 1 s must be pruned so idle screen is app-limited"
        );
        assert_eq!(
            bitrate.acked_delivery_bps(after_idle),
            None,
            "stale delivered entries older than DELIVERED_WINDOW must not stretch span"
        );

        // Even if sustained delay overuse arrives after a 2 s delivery stall while high-rate media
        // has resumed (`!is_application_limited`), stale `delivered` samples must be pruned rather
        // than stretching `span` and collapsing target down to the floor.
        let target_before = bitrate.target;
        let mut stall_now = after_idle;
        // Seed old delivered samples 2 s in the past, then resume high-rate media only.
        for i in 0..4 {
            bitrate.on_delivered(stall_now + i * 40 * MS, 40_000);
        }
        stall_now += 2 * SECOND;
        for step in 1..=8 {
            stall_now += 33_333;
            bitrate.on_media(stall_now, 400_000);
            bitrate.on_delay(stall_now, 10_000 + step * 20_000);
        }
        assert!(
            !bitrate.is_application_limited(stall_now),
            "resumed high-rate media must not be application-limited"
        );
        assert!(
            bitrate.overuse_streak >= OVERUSE_EVALUATIONS,
            "sustained delay ramp must trigger overuse evaluation"
        );
        bitrate.evaluate(stall_now, 0.0, i64::MIN, f64::INFINITY);
        // Must take a single normal 0.85x multiplicative step, NOT collapse toward ~400 kbps.
        assert!(bitrate.target < target_before);
        assert!(
            bitrate.target >= target_before * DECREASE_FACTOR - 1.0,
            "stale delivered entries must not cause false collapse: before={target_before} after={}",
            bitrate.target
        );
    }

    /// Item #7: low-fps streams (e.g. 15 fps quality rung) must detect sustained > 1% frame loss
    /// instead of being permanently blind behind the fixed 20-frames-per-1-second floor, while
    /// 1 fps idle heartbeats do not false-trigger.
    #[test]
    fn fifteen_fps_sustained_loss_decreases_bitrate_while_idle_heartbeat_does_not() {
        let mut low_fps = Bitrate::new(1200, VideoCodec::H264);
        let mut now = 0i64;
        for frame in 1..=60u32 {
            now += 66_667; // 15 fps over 4 s
            low_fps.on_counts(now, frame, frame / 10); // ~10% loss events
            low_fps.evaluate(now, 0.0, i64::MIN, f64::INFINITY);
        }
        assert!(
            low_fps.target_bps() < BITRATE_START,
            "15 fps with 10% loss must lower bitrate, stayed at {}",
            low_fps.target_bps()
        );

        let mut idle = Bitrate::new(1200, VideoCodec::H264);
        let mut idle_now = 0i64;
        for frame in 1..=5u32 {
            idle_now += SECOND; // 1 fps idle heartbeat (cumulative loss_events)
            idle.on_counts(idle_now, frame, u32::from(frame >= 3));
            idle.evaluate(idle_now, 0.0, i64::MIN, f64::INFINITY);
        }
        assert_eq!(
            idle.target_bps(),
            BITRATE_START,
            "1 fps idle heartbeat must not false-trigger loss-share decrease"
        );

        let mut five_fps = Bitrate::new(1200, VideoCodec::H264);
        let mut five_now = 0i64;
        for frame in 1..=15u32 {
            five_now += 200 * MS; // 5 fps over 3 s
            five_fps.on_counts(five_now, frame, frame / 5);
            five_fps.evaluate(five_now, 0.0, i64::MIN, f64::INFINITY);
        }
        assert!(
            five_fps.target_bps() < BITRATE_START,
            "5 fps with sustained loss over 3 s must lower bitrate, stayed at {}",
            five_fps.target_bps()
        );
    }
}
