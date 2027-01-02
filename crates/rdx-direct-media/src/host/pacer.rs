//! Pacing and capacity estimation (§7.3) and the average-rate cap (§6.5).

use std::collections::VecDeque;

use crate::consts::*;

/// One FEEDBACK spread sample (§5.11).
#[derive(Debug, Clone, Copy)]
pub(crate) struct SpreadSample {
    pub shards: u16,
    pub recv_spread_us: u32,
    pub send_spread_us: u32,
}

/// What a spread sample did to the pace.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PaceChange {
    None,
    /// The up-probe raised the pace.
    Raised,
    /// The bottleneck rule set the pace from the measured capacity.
    Cut {
        pace_before_bps: u64,
    },
}

/// What the attempt saw of its path when a spread sample came (§7.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PathState {
    /// No loss in the last FEC_HISTORY and the newest frame met no queue. `sent_at` is when the sample's frame began
    /// to leave, on the host clock.
    Quiet { sent_at: i64 },
    /// Anything else, or not known.
    Unsettled,
}

/// A small sample (at most JITTER_SAMPLE_SHARDS shards) kept to tell the path's jitter (§7.3).
#[derive(Debug, Clone, Copy)]
struct SmallSample {
    at: i64,
    excess_us: i64,
    capacity_bps: i64,
}

/// What a pacer learned of its path, for the next attempt on it (§7.3): its pace, the bottleneck samples it had
/// not acted on yet, and its constrained hold.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct PaceLearned {
    pace_bps: u64,
    high: Vec<f64>,
    constrained_until: i64,
}

#[derive(Debug)]
pub(crate) struct Pacer {
    pub pace_bps: u64,
    pace_max: u64,
    /// PACE_MIN, or QUALITY_PACE_MIN in a `quality` session ("Floors").
    pub pace_min: u64,
    datagram_size: usize,
    burst_start: i64,
    burst_bytes: usize,
    burst_shards: usize,
    /// Consecutive samples above the bottleneck ratio with their capacities.
    high: Vec<f64>,
    /// Consecutive agreeing 4–7 shard low-bitrate bottleneck samples (kept separate from `high`
    /// and up-probe state so small P-frames never spoil high-jitter relay probes).
    small_high: Vec<f64>,
    probe_start: i64,
    probe_samples: usize,
    probe_clean: bool,
    /// Until when the path counts as constrained by a pace decision (§7.7).
    pub constrained_until: i64,
    overflow_times: VecDeque<i64>,
    last_overflow_cut: i64,
    /// Average-rate token bucket in bits.
    bucket_bits: f64,
    bucket_at: i64,
    pub last_capacity_bps: Option<u64>,
    /// The newest small samples, for the path's jitter.
    small: VecDeque<SmallSample>,
    /// The pace the newest bottleneck cut lowered, until the pace is back at it, a local overflow cut it or the path
    /// lost anything: a quiet path's clean samples take the cut back towards it (§7.3).
    recover_to: Option<u64>,
    /// When a sample last changed the pace, or an overflow cut it: only a frame sent from then on was sent at it.
    paced_since: i64,
    /// The paces a quiet path's frames sent at them kept up with, and when last, oldest first: a cut is taken back
    /// no higher than the highest of the last KEPT_UP_HISTORY (§7.3). A cut of a pace a take-back reached drops those
    /// from that pace up.
    kept_up: VecDeque<(i64, u64)>,
    /// Whether the pace is one a take-back step set, unchanged since.
    is_taken_back: bool,
    /// Consecutive RTT windows with ECN CE marks (Direct v2 RFC 9331).
    ecn_ce_rtts: u32,
}

impl Pacer {
    pub fn new(now: i64, datagram_size: usize) -> Self {
        let pace_max = if datagram_size >= DATAGRAM_LAN as usize {
            PACE_MAX_LAN
        } else {
            PACE_MAX_DEFAULT
        };
        Self {
            pace_bps: PACE_START.min(pace_max),
            pace_max,
            pace_min: PACE_MIN,
            datagram_size,
            burst_start: i64::MIN / 2,
            burst_bytes: 0,
            burst_shards: 0,
            high: Vec::new(),
            small_high: Vec::new(),
            probe_start: now,
            probe_samples: 0,
            probe_clean: true,
            constrained_until: i64::MIN,
            overflow_times: VecDeque::new(),
            last_overflow_cut: i64::MIN / 2,
            bucket_bits: AVERAGE_BUCKET_BITS as f64,
            bucket_at: now,
            last_capacity_bps: None,
            small: VecDeque::new(),
            recover_to: None,
            paced_since: now,
            kept_up: VecDeque::new(),
            is_taken_back: false,
            ecn_ce_rtts: 0,
        }
    }

    pub fn set_datagram_size(&mut self, datagram_size: usize) {
        self.datagram_size = datagram_size;
        self.pace_max = if datagram_size >= DATAGRAM_LAN as usize {
            PACE_MAX_LAN
        } else {
            PACE_MAX_DEFAULT
        };
        self.pace_bps = self.pace_bps.clamp(self.pace_min, self.pace_max);
    }

    pub fn learned(&self) -> PaceLearned {
        PaceLearned {
            pace_bps: self.pace_bps,
            high: self.high.clone(),
            constrained_until: self.constrained_until,
        }
    }

    /// A new attempt's pacer takes up what the last attempt on its path learned: its pace, never above a new
    /// pacer's start and within this pacer's bounds, the bottleneck samples it had not acted on, which the next
    /// samples continue, and its constrained hold.
    pub fn resume(&mut self, learned: &PaceLearned) {
        self.pace_bps = learned
            .pace_bps
            .min(self.pace_bps)
            .clamp(self.pace_min, self.pace_max);
        self.high = learned.high.clone();
        self.constrained_until = self.constrained_until.max(learned.constrained_until);
    }

    /// Seeds the initial startup pace from path/policy limits before feedback arrives, preventing
    /// a 300 Mbps cold-start IDR blast into a shallow cellular or relayed queue.
    pub fn seed_pace(&mut self, now: i64, pace_bps: u64) {
        let seeded = pace_bps.clamp(self.pace_min, self.pace_max);
        if seeded < self.pace_bps {
            self.pace_bps = seeded;
            self.paced_since = now;
        }
    }

    fn burst_duration(&self) -> i64 {
        (self.burst_bytes as i64 * 8 * 1_000_000) / self.pace_bps as i64
    }

    fn burst_due(&self) -> i64 {
        self.burst_start + self.burst_duration()
    }

    fn refill(&mut self, now: i64) {
        let elapsed = (now - self.bucket_at).max(0) as f64;
        self.bucket_bits = (self.bucket_bits + elapsed * AVERAGE_RATE_BPS as f64 / 1e6)
            .min(AVERAGE_BUCKET_BITS as f64);
        self.bucket_at = now;
    }

    /// Shard count above which a frame spans multiple pacing bursts at the current pace.
    pub(crate) fn multi_burst_threshold(&self) -> usize {
        self.burst_shards_limit(self.datagram_size)
            .min(BURST_SHARDS)
    }

    /// Maximum shards in one burst for packets of `bytes`.
    /// Below `LOW_RATE_BURST_BELOW_BPS` (30 Mbps), scales down toward 1.5 ms of wire time (min 2 shards)
    /// so cellular and constrained links send smooth 2–4 shard paces instead of 20 KB microbursts.
    /// On Windows, once the pacer has proven the path carries more than `PACE_START` (300 Mbps),
    /// scales bursts toward `BURST_BYTES` (64 KiB) so the inter-burst wait stays above ~1.5 ms
    /// without bursting past 16 shards on unprobed or relayed links.
    fn burst_shards_limit(&self, bytes: usize) -> usize {
        if self.pace_bps < LOW_RATE_BURST_BELOW_BPS {
            let target_bits = u128::from(self.pace_bps) * 1_500 / 1_000_000;
            let datagram_bits = (bytes.max(1) as u128) * 8;
            return ((target_bits / datagram_bits) as usize)
                .clamp(LOW_RATE_BURST_MIN_SHARDS, BURST_SHARDS);
        }
        #[cfg(windows)]
        if self.pace_bps > PACE_START {
            let target_bytes = (u128::from(self.pace_bps) * 1_500 / 8_000_000) as usize;
            let clamped = target_bytes.min(BURST_BYTES);
            return (clamped / bytes.max(1)).max(BURST_SHARDS);
        }
        let _ = bytes;
        BURST_SHARDS
    }

    /// When a packet of `bytes` may be sent: `now` or a later time.
    pub fn ready_at(&mut self, now: i64, bytes: usize) -> i64 {
        let due = self.burst_due();
        let max_shards = self.burst_shards_limit(bytes);
        let pace_at = if now >= due
            || (self.burst_shards < max_shards && self.burst_bytes + bytes <= BURST_BYTES)
        {
            now
        } else {
            due
        };
        self.refill(now);
        let bits = (bytes * 8) as f64;
        // Keep AUDIO_BUCKET_RESERVE bits available so video bursts never starve AUDIO into OverBudget drops.
        let cap_at = if self.bucket_bits >= bits + AUDIO_BUCKET_RESERVE {
            now
        } else {
            // Once the average-rate bucket empties, refill enough for a full burst instead of waking
            // every ~48 µs for a single packet (which spins 100% CPU under SPIN_BELOW).
            #[cfg(windows)]
            let cap_shards = max_shards.max(32);
            #[cfg(not(windows))]
            let cap_shards = max_shards;
            let refill_bits = (((cap_shards * bytes * 8) as f64).max(bits) + AUDIO_BUCKET_RESERVE)
                .min(AVERAGE_BUCKET_BITS as f64);
            now + ((refill_bits - self.bucket_bits) * 1e6 / AVERAGE_RATE_BPS as f64).ceil() as i64
        };
        pace_at.max(cap_at)
    }

    pub fn on_sent(&mut self, now: i64, bytes: usize) {
        let burst_duration = self.burst_duration();
        let due = self.burst_start.saturating_add(burst_duration);
        let max_shards = self.burst_shards_limit(bytes);
        if now >= due || self.burst_shards >= max_shards || self.burst_bytes + bytes > BURST_BYTES {
            // Keep bounded catch-up across small timer wake overshoots (up to 2 ms, capped at one burst
            // interval) so high-rate pacing stays on target on Windows without bursting after idle pauses.
            if self.burst_bytes > 0 && now >= due && now.saturating_sub(due) <= 2 * MS {
                self.burst_start = due.max(now.saturating_sub(burst_duration));
            } else {
                self.burst_start = now;
            }
            self.burst_bytes = 0;
            self.burst_shards = 0;
        }
        self.burst_bytes += bytes;
        self.burst_shards += 1;
        self.refill(now);
        self.bucket_bits -= (bytes * 8) as f64;
    }

    /// AUDIO (the Direct audio design, §4.5): `bytes` taken from the average-rate bucket at `now`, never waited
    /// for. False, and nothing taken, when the bucket does not hold them. The burst and the pace do not see
    /// them, so the video that follows is paced as if they had not been sent.
    pub fn debit(&mut self, now: i64, bytes: usize) -> bool {
        self.refill(now);
        let bits = (bytes * 8) as f64;
        if self.bucket_bits < bits {
            return false;
        }
        self.bucket_bits -= bits;
        true
    }

    /// A FEEDBACK spread sample (`sample_shards >= PACER_MIN_SAMPLE_SHARDS`), and what the attempt saw of the path when it came.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn on_sample(&mut self, now: i64, sample: SpreadSample, path: PathState) -> PaceChange {
        self.on_sample_with_overflow(now, sample, path, false)
    }

    /// A FEEDBACK spread sample with an indicator of whether queue-overflow loss scaled the send spread.
    pub fn on_sample_with_overflow(
        &mut self,
        now: i64,
        sample: SpreadSample,
        path: PathState,
        loss_scaled: bool,
    ) -> PaceChange {
        if sample.shards < PACER_MIN_SAMPLE_SHARDS || sample.recv_spread_us == 0 {
            return PaceChange::None;
        }
        let ratio = sample.recv_spread_us as f64 / sample.send_spread_us.max(1) as f64;
        let excess = sample.recv_spread_us as i64 - sample.send_spread_us as i64;
        let capacity = (sample.shards as f64 - 1.0) * self.datagram_size as f64 * 8.0 * 1e6
            / sample.recv_spread_us as f64;
        // A sample is judged by the jitter told before it.
        let jitter_us = self.jitter_us(now);
        if sample.shards < PACER_PROBE_MIN_SHARDS {
            // 4–7 shard P-frames drive downward bottleneck cuts on constrained links (excess well
            // above path jitter, 3 agreeing samples, measured < current pace), and when clean on a
            // low-pace multi-burst link (where burst_shards_limit is 2–3 shards) still feed quiet
            // take-back / up-probe below so pace is not trapped low. They never pollute `small`
            // jitter history, spoil up-probes, or cut on high-jitter relays.
            let small_bottleneck = ratio > BOTTLENECK_RATIO
                && excess >= BOTTLENECK_EXCESS_MIN.max(jitter_us.saturating_mul(2));
            if small_bottleneck {
                let measured = ((0.9 * capacity) as u64).clamp(self.pace_min, self.pace_max);
                if measured < self.pace_bps {
                    self.small_high.push(capacity);
                    if self.small_high.len() >= BOTTLENECK_SAMPLES {
                        let mut capacities = std::mem::take(&mut self.small_high);
                        capacities.sort_by(f64::total_cmp);
                        if is_agreed(&capacities) {
                            let median = capacities[capacities.len() / 2];
                            let measured =
                                ((0.9 * median) as u64).clamp(self.pace_min, self.pace_max);
                            if measured < self.pace_bps {
                                self.high.clear();
                                self.restart_probe(now);
                                return self.apply_cut(now, median as u64, measured);
                            }
                        }
                    }
                    return PaceChange::None;
                }
            }
            self.small_high.clear();
            let multi_burst = self.multi_burst_threshold();
            if (sample.shards as usize) <= multi_burst || ratio > PROBE_RATIO {
                return PaceChange::None;
            }
        } else {
            self.keep_small(now, sample.shards, excess, capacity);
            let is_bottleneck = ratio > BOTTLENECK_RATIO && excess >= BOTTLENECK_EXCESS_MIN;
            if is_bottleneck {
                let measured = ((0.9 * capacity) as u64).clamp(self.pace_min, self.pace_max);
                // 1-sample emergency overflow cut when queue-overflow loss scaled a severe multi-burst
                // sample (>2.5x ratio and >=10 ms excess above jitter), or after 2 consecutive severe
                // samples on a lossless deep buffer. Requiring `loss_scaled` for a 1-sample cut avoids
                // false cuts on a single lossless 30 ms Wi-Fi jitter spike before jitter history fills.
                let is_emergency = sample.shards as usize > BURST_SHARDS
                    && measured < self.pace_bps
                    && ratio > EMERGENCY_BOTTLENECK_RATIO
                    && excess >= EMERGENCY_BOTTLENECK_EXCESS_MIN.max(jitter_us)
                    && (loss_scaled || !self.high.is_empty());
                if is_emergency {
                    self.high.clear();
                    self.small_high.clear();
                    self.restart_probe(now);
                    return self.apply_cut(now, capacity as u64, measured);
                }
                self.high.push(capacity);
                // An excess the path's jitter gives as well still counts towards a run, but is no reason to hold the
                // up-probe back.
                if excess >= jitter_us || self.high.len() >= BOTTLENECK_SAMPLES {
                    self.restart_probe(now);
                }
                if self.high.len() >= BOTTLENECK_SAMPLES {
                    let mut capacities = std::mem::take(&mut self.high);
                    self.small_high.clear();
                    capacities.sort_by(f64::total_cmp);
                    let median = capacities[capacities.len() / 2];
                    let measured = ((0.9 * median) as u64).clamp(self.pace_min, self.pace_max);
                    // A run lowers to what it measured; it raises only when its samples agree, and by one step.
                    let ceiling = if is_agreed(&capacities) {
                        (self.pace_bps as f64 * BOTTLENECK_RAISE_MAX) as u64
                    } else {
                        self.pace_bps
                    };
                    return self.apply_cut(now, median as u64, measured.min(ceiling));
                }
                return PaceChange::None;
            }
        }
        // Single-burst samples do not prove the path kept up with a multi-burst pace and must not
        // clear an in-progress bottleneck streak. They also measure the send loop against the link's
        // serialization rather than the pace against capacity, so only multi-burst samples count for
        // the up-probe, and only an excess that is measurable and more than the path's jitter gives
        // spoils one.
        let multi_burst = self.multi_burst_threshold();
        if sample.shards as usize > multi_burst {
            // Only >= PACER_PROBE_MIN_SHARDS samples feed `high`; small P-frames must not break its streak.
            if sample.shards >= PACER_PROBE_MIN_SHARDS {
                self.high.clear();
            }
            self.small_high.clear();
            let is_spoiled = ratio > PROBE_RATIO && excess >= PROBE_EXCESS_MIN.max(jitter_us);
            if is_spoiled {
                self.probe_clean = false;
            }
            self.probe_samples += 1;
            // Taken back only while the path keeps up with the pace: a link slower than the pace shows in every
            // multi-burst sample's ratio, also in those too small for their excess to spoil a window. Only a frame
            // sent at the pace tells: the samples of frames sent before a step, which come in after it, would take
            // the next step on what they read of the last pace.
            let has_kept_up = ratio <= PROBE_RATIO;
            let is_at_pace =
                matches!(path, PathState::Quiet { sent_at } if sent_at >= self.paced_since);
            if has_kept_up && is_at_pace {
                self.keep_up(now);
                if self.take_back(now) {
                    return PaceChange::Raised;
                }
            }
        }
        // A clean window short of samples stays open: sparse content (a text change every 533 ms) would otherwise
        // restart every window with four samples and never raise.
        let is_short = self.probe_clean && self.probe_samples < PROBE_SAMPLES;
        if now - self.probe_start >= PROBE_WINDOW && !is_short {
            let raise = self.probe_clean;
            self.restart_probe(now);
            if raise && self.pace_bps < self.pace_max {
                self.pace_bps = ((self.pace_bps as f64 * 1.25) as u64).min(self.pace_max);
                self.paced_since = now;
                self.is_taken_back = false;
                return PaceChange::Raised;
            }
        }
        PaceChange::None
    }

    /// Commits a bottleneck pace update: lowers `pace_bps` (or holds/raises it on an agreed run),
    /// records take-back state when lowered, and marks the path constrained below
    /// `CONSTRAINED_BELOW_PACE`.
    fn apply_cut(&mut self, now: i64, capacity_bps: u64, next_pace_bps: u64) -> PaceChange {
        let pace_before_bps = self.pace_bps;
        self.last_capacity_bps = Some(capacity_bps);
        self.pace_bps = next_pace_bps;
        self.paced_since = now;
        // A run that lowers the pace is taken back towards the pace it lowered, the newest such run's;
        // one that holds or raises it leaves what is being taken back as it was. A run that lowers a pace a
        // take-back reached shows the path no longer carries it, so the paces kept up with from it up no
        // longer bound the next take-back: each slowdown is taken back once, not back and forth.
        if self.pace_bps < pace_before_bps {
            self.recover_to = Some(pace_before_bps);
            if self.is_taken_back {
                self.kept_up.retain(|(_, pace)| *pace < pace_before_bps);
            }
        }
        self.is_taken_back = false;
        if self.pace_bps < CONSTRAINED_BELOW_PACE {
            self.constrained_until = now + CONSTRAINED_HOLD;
        }
        PaceChange::Cut { pace_before_bps }
    }

    /// A multi-burst sample of a frame sent at the pace that kept up with it, on a quiet path, while a cut is being
    /// taken back (§7.3): one up-probe step, never above the pace the cut lowered nor above the highest pace the path
    /// kept up with in the last KEPT_UP_HISTORY, and the up-probe's window starts again from it. False when no cut
    /// is being taken back, also once another rule raised the pace to it or past it, and at that highest pace.
    fn take_back(&mut self, now: i64) -> bool {
        let Some(cut_from) = self.recover_to.filter(|cut_from| self.pace_bps < *cut_from) else {
            self.recover_to = None;
            return false;
        };
        let kept_up = self
            .kept_up
            .iter()
            .map(|(_, pace)| *pace)
            .max()
            .unwrap_or(0);
        let target = cut_from.min(kept_up);
        if self.pace_bps >= target {
            return false;
        }
        self.pace_bps = ((self.pace_bps as f64 * RECOVERY_STEP) as u64).min(target);
        if self.pace_bps >= cut_from {
            self.recover_to = None;
        }
        self.is_taken_back = true;
        self.paced_since = now;
        self.restart_probe(now);
        true
    }

    /// The path's jitter (§7.3): the spread of its recent small samples' excesses, when the capacities
    /// they read disagree, as the samples of frames that jitter bunched do. 0 with fewer than JITTER_SAMPLES_MIN of
    /// them, and when their capacities are within BOTTLENECK_AGREEMENT of each other's middle, as a bottleneck makes
    /// them: there the spread is the bottleneck's own serialization of frames of different sizes.
    fn jitter_us(&mut self, now: i64) -> i64 {
        while self
            .small
            .front()
            .is_some_and(|kept| now - kept.at > JITTER_HISTORY)
        {
            self.small.pop_front();
        }
        let len = self.small.len();
        if len < JITTER_SAMPLES_MIN {
            return 0;
        }
        debug_assert!(len <= JITTER_SAMPLES);
        let mut capacities = [0i64; JITTER_SAMPLES];
        for (slot, kept) in capacities.iter_mut().zip(self.small.iter()) {
            *slot = kept.capacity_bps;
        }
        let (low, high) = spread(&mut capacities[..len]);
        if high as f64 <= low as f64 * BOTTLENECK_AGREEMENT * BOTTLENECK_AGREEMENT {
            return 0;
        }
        let mut excesses = [0i64; JITTER_SAMPLES];
        for (slot, kept) in excesses.iter_mut().zip(self.small.iter()) {
            *slot = kept.excess_us;
        }
        let (low, high) = spread(&mut excesses[..len]);
        high - low
    }

    fn keep_small(&mut self, now: i64, shards: u16, excess_us: i64, capacity: f64) {
        if shards as usize > JITTER_SAMPLE_SHARDS {
            return;
        }
        if self.small.len() == JITTER_SAMPLES {
            self.small.pop_front();
        }
        self.small.push_back(SmallSample {
            at: now,
            excess_us,
            capacity_bps: capacity as i64,
        });
    }

    /// Keeps the pace as one a quiet path kept up with at `now`, dropping what is older than KEPT_UP_HISTORY.
    fn keep_up(&mut self, now: i64) {
        while self
            .kept_up
            .front()
            .is_some_and(|(at, _)| now - at > KEPT_UP_HISTORY)
        {
            self.kept_up.pop_front();
        }
        self.kept_up.retain(|(_, pace)| *pace != self.pace_bps);
        self.kept_up.push_back((now, self.pace_bps));
    }

    fn restart_probe(&mut self, now: i64) {
        self.probe_start = now;
        self.probe_samples = 0;
        self.probe_clean = true;
    }

    /// The attempt heard of a lost shard or a new loss event (§7.3): the cut being taken back is taken back no
    /// further. A path quiet again after it is quiet for the cut that comes next, never for this one, so a shallow
    /// bottleneck that a step overflowed takes no more steps towards that pace once it is quiet again.
    pub fn on_loss(&mut self) {
        self.recover_to = None;
    }

    /// Direct v2 ECN CE in a completed RTT window: cancels quiet take-back, restarts the up-probe,
    /// and trims the pace proportionally if CE persists across 2+ consecutive RTTs while
    /// `pace_bps > target_bps` (never below `target_bps` or `pace_min`).
    pub fn on_ecn_ce(&mut self, now: i64, alpha: f64, target_bps: u64) -> bool {
        self.recover_to = None;
        self.restart_probe(now);
        self.ecn_ce_rtts = self.ecn_ce_rtts.saturating_add(1);
        if self.ecn_ce_rtts >= 2 && self.pace_bps > target_bps {
            let factor = (1.0 - alpha.clamp(0.0, 1.0) / 2.0).max(DECREASE_FACTOR);
            let trimmed = ((self.pace_bps as f64 * factor) as u64)
                .max(target_bps)
                .max(self.pace_min);
            if trimmed < self.pace_bps {
                self.pace_bps = trimmed;
                self.paced_since = now;
                self.is_taken_back = false;
                if self.pace_bps < CONSTRAINED_BELOW_PACE {
                    self.constrained_until = now + CONSTRAINED_HOLD;
                }
                return true;
            }
        }
        false
    }

    /// Clears the consecutive ECN CE streak after a clean RTT window.
    pub fn on_ecn_clean(&mut self) {
        self.ecn_ce_rtts = 0;
    }

    /// §5.16: three local queue overflows within 100 ms cut the pace × 0.8, at most once per 100 ms.
    pub fn on_overflow(&mut self, now: i64) -> bool {
        self.overflow_times.push_back(now);
        while self
            .overflow_times
            .front()
            .is_some_and(|at| now - at > OVERFLOW_WINDOW)
        {
            self.overflow_times.pop_front();
        }
        if self.overflow_times.len() < OVERFLOW_COUNT
            || now - self.last_overflow_cut < OVERFLOW_WINDOW
        {
            return false;
        }
        self.overflow_times.clear();
        self.small_high.clear();
        self.last_overflow_cut = now;
        self.recover_to = None;
        self.is_taken_back = false;
        self.pace_bps = ((self.pace_bps as f64 * 0.8) as u64).max(self.pace_min);
        self.paced_since = now;
        self.constrained_until = now + CONSTRAINED_HOLD;
        self.restart_probe(now);
        true
    }
}

/// The second lowest and the second highest of `values` (at least three): their spread, without either extreme.
fn spread(values: &mut [i64]) -> (i64, i64) {
    values.sort_unstable();
    (values[1], values[values.len() - 2])
}

/// Whether every capacity of a sorted bottleneck run is within BOTTLENECK_AGREEMENT of its median (§7.3).
fn is_agreed(sorted: &[f64]) -> bool {
    let median = sorted[sorted.len() / 2];
    sorted
        .iter()
        .all(|capacity| (capacity / median).max(median / capacity) <= BOTTLENECK_AGREEMENT)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bursts_of_sixteen_then_wait_for_the_pace() {
        let mut pacer = Pacer::new(0, 1400);
        assert_eq!(pacer.pace_bps, PACE_START);
        let mut now = 0;
        for _ in 0..16 {
            assert_eq!(pacer.ready_at(now, 1400), now);
            pacer.on_sent(now, 1400);
            now += 1;
        }
        let due = pacer.ready_at(now, 1400);
        assert_eq!(due, (16 * 1400 * 8 * 1_000_000) / PACE_START as i64);
        pacer.on_sent(due, 1400);
        assert_eq!(pacer.ready_at(due + 1, 1400), due + 1, "the next burst");

        // On Windows once the pace climbs past PACE_START, bursts scale toward BURST_BYTES (64 KiB)
        // so the inter-burst wait stays well above SPIN_BELOW (600 µs) instead of spinning 100% CPU.
        #[cfg(windows)]
        {
            let mut fast = Pacer::new(0, 1400);
            fast.pace_bps = 400_000_000;
            let mut count = 0usize;
            while fast.ready_at(count as i64, 1400) == count as i64 {
                fast.on_sent(count as i64, 1400);
                count += 1;
            }
            assert!(count > BURST_SHARDS, "expected scaled burst, got {count}");
            assert!(count * 1400 <= BURST_BYTES);
            let wait = fast.ready_at(count as i64, 1400) - count as i64;
            assert!(wait > SPIN_BELOW, "burst wait {wait} µs <= {SPIN_BELOW}");
        }
    }

    #[test]
    fn bottleneck_sets_pace_to_ninety_percent_of_capacity() {
        let mut pacer = Pacer::new(0, 1400);
        // 30 Mbps link: 15 intervals of 1400 bytes take 5600 us; sent in 800 us.
        let sample = SpreadSample {
            shards: 16,
            recv_spread_us: 5600,
            send_spread_us: 800,
        };
        assert_eq!(
            pacer.on_sample(10, sample, PathState::Unsettled),
            PaceChange::None
        );
        assert_eq!(
            pacer.on_sample(20, sample, PathState::Unsettled),
            PaceChange::None
        );
        assert_eq!(
            pacer.on_sample(30, sample, PathState::Unsettled),
            PaceChange::Cut {
                pace_before_bps: PACE_START
            }
        );
        assert_eq!(pacer.pace_bps, 27_000_000);
        assert!(pacer.constrained_until > 30);
    }

    /// §7.3: a bottleneck run raises the pace only when all its samples agree with its median, and then by at most
    /// the up-probe's step. On a jittery link a burst's shards arrive bunched behind one the jitter held back, so a
    /// small frame can read far more than the link carries, by a different amount each time: on `relay` (8 Mbps,
    /// 10 ms of jitter) runs read 61, 6 and 28 Mbps, and 21, 19 and 36, and their medians raised a pace of about
    /// 7 Mbps to 25 and 19 Mbps; one that read 15, 12 and 18 agreed by chance and raised it to 13 Mbps. Each pace
    /// overflowed the link. A link that got faster reads its new rate in each sample, run after run, as `ratestep`
    /// did after its slow phase.
    #[test]
    fn a_bottleneck_run_raises_the_pace_only_when_its_samples_agree() {
        let mut pacer = Pacer::new(0, 1400);
        pacer.pace_min = QUALITY_PACE_MIN;
        let mut at = 0;
        let mut run = |pacer: &mut Pacer, links: [u64; 3]| {
            for link_bps in links {
                at += 10;
                pacer.on_sample(at, over_link(16, link_bps), PathState::Unsettled);
            }
            pacer.pace_bps
        };
        let paced = run(&mut pacer, [7_250_000; 3]);
        assert!(
            (6_500_000..6_550_000).contains(&paced),
            "cut to the link: {paced}"
        );
        for bunched in [
            [61_227_000, 6_058_000, 28_269_000],
            [20_582_000, 19_168_000, 35_766_000],
        ] {
            assert_eq!(run(&mut pacer, bunched), paced, "{bunched:?}");
        }
        let agreed = run(&mut pacer, [14_896_000, 12_319_000, 17_689_000]);
        assert_eq!(agreed, (paced as f64 * 1.25) as u64, "one step");
        let mut steps = vec![agreed];
        for _ in 0..8 {
            steps.push(run(&mut pacer, [50_000_000, 46_153_000, 50_000_000]));
        }
        let faster = *steps.last().expect("steps");
        assert!(
            (44_900_000..45_100_000).contains(&faster),
            "raised to the faster link: {steps:?}"
        );
        assert!(
            steps
                .windows(2)
                .all(|pair| pair[1] as f64 <= pair[0] as f64 * 1.25 + 1.0),
            "{steps:?}"
        );
    }

    /// Samples of a frame of `shards` shards over a link of `link_bps`, sent at the start pace.
    fn over_link(shards: u16, link_bps: u64) -> SpreadSample {
        let bits = (shards as u64 - 1) * 1400 * 8;
        SpreadSample {
            shards,
            recv_spread_us: (bits * 1_000_000 / link_bps) as u32,
            send_spread_us: (bits * 1_000_000 / PACE_START) as u32,
        }
    }

    /// A bottleneck sample of a 460-shard frame that reads `capacity_bps`: its receive spread is 1.5 × its send spread,
    /// several ms over it.
    fn reading(capacity_bps: u64) -> SpreadSample {
        let recv = 459 * 1400 * 8 * 1_000_000 / capacity_bps;
        SpreadSample {
            shards: 460,
            recv_spread_us: recv as u32,
            send_spread_us: (recv * 2 / 3) as u32,
        }
    }

    /// What happens between a cut and the samples that would take it back.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Between {
        Nothing,
        /// A local queue overflow cuts the pace again.
        Overflow,
        /// The attempt hears of a lost shard or a loss event.
        Loss,
    }

    /// §7.3: a cut on a path that then loses nothing and queues nothing is taken back one up-probe step per clean
    /// multi-burst sample, up to the pace it cut, which the path had been seen to keep up with, where the up-probe
    /// takes one step per clean window of 2 s and 5 samples. Not on a path that is not quiet, not by a sample that
    /// spoils, not by one whose shards arrived more than a tenth slower than they were sent, though too few to spoil
    /// (the path is slower than the pace), not by one of a frame sent before the pace last changed (the cut, or the
    /// last step), and not after a local queue overflow cut the pace again or the path lost anything. On the owner's
    /// routed wired LAN (2026-10-19, `dm_replay` between two Macs) the path carried 285-654 Mbps from one 600 kB frame
    /// to the next; one run cut 586 Mbps to 297, and 20 s later the windows had brought it back to 464 only.
    #[test]
    fn a_cut_on_a_quiet_path_is_taken_back_per_clean_sample() {
        let before = 586_000_000;
        let clean = |pace| paced(460, pace, 0);
        let spoiled = |pace| paced(460, pace, paced(460, pace, 0).send_spread_us / 5);
        // Two bursts and a shard 15 % slower than sent: about 180 µs, below PROBE_EXCESS_MIN.
        let lagging = |pace| paced(33, pace, paced(33, pace, 0).send_spread_us * 3 / 20);
        // Quiet, the sample's frame sent 1 ms before its sample came, (stale) before the cut, or after the cut but
        // before the first step; and Unsettled.
        let quiet = |now: i64| PathState::Quiet {
            sent_at: now - 1_000,
        };
        let stale = |_| PathState::Quiet { sent_at: 0 };
        let before_the_step = |now: i64| PathState::Quiet {
            sent_at: (now - 1_000).min(532_000),
        };
        let unsettled = |_| PathState::Unsettled;
        type Row = (
            &'static str,
            fn(i64) -> PathState,
            fn(u64) -> SpreadSample,
            Between,
            usize,
        );
        let rows: [Row; 8] = [
            ("quiet, clean", quiet, clean, Between::Nothing, 4),
            ("unsettled, clean", unsettled, clean, Between::Nothing, 0),
            ("quiet, spoiled", quiet, spoiled, Between::Nothing, 0),
            ("quiet, lagging", quiet, lagging, Between::Nothing, 0),
            (
                "quiet, sent before the cut",
                stale,
                clean,
                Between::Nothing,
                0,
            ),
            (
                "quiet, sent before the last step",
                before_the_step,
                clean,
                Between::Nothing,
                1,
            ),
            (
                "quiet, clean, overflowed",
                quiet,
                clean,
                Between::Overflow,
                0,
            ),
            ("quiet, clean, lost", quiet, clean, Between::Loss, 0),
        ];
        for (what, path_at, sample_at, between, steps) in rows {
            let mut pacer = Pacer::new(0, 1400);
            pacer.pace_bps = before;
            pacer.on_sample(5, clean(before), PathState::Quiet { sent_at: 4 });
            for at in [10, 20, 30] {
                pacer.on_sample(at, reading(330_000_000), PathState::Unsettled);
            }
            assert!(
                (296_000_000..298_000_000).contains(&pacer.pace_bps),
                "{what}: cut to 0.9 × 330 Mbps, {}",
                pacer.pace_bps
            );
            match between {
                Between::Nothing => {}
                Between::Overflow => {
                    for at in [40, 50, 60] {
                        pacer.on_overflow(at);
                    }
                }
                Between::Loss => pacer.on_loss(),
            }
            let cut = pacer.pace_bps;
            let mut paces = Vec::new();
            for step in 1..=4 {
                let sample = sample_at(pacer.pace_bps);
                pacer.on_sample(step * 533_000, sample, path_at(step * 533_000));
                paces.push(pacer.pace_bps);
            }
            match steps {
                4 => {
                    // Three steps of 1.25 × from 297 Mbps, 580 Mbps, and the fourth stops at the pace the cut lowered.
                    let mut steps = vec![cut];
                    steps.extend_from_slice(&paces);
                    assert!(
                        steps
                            .windows(2)
                            .all(|pair| pair[0] < pair[1] && pair[1] <= before),
                        "{what}: {paces:?}"
                    );
                    assert!(
                        (579_000_000..581_000_000).contains(&paces[2]),
                        "{what}: {paces:?}"
                    );
                    assert_eq!(paces[3], before, "{what}: {paces:?}");
                    let next = paced(460, before, 0);
                    assert_eq!(
                        pacer.on_sample(5 * 533_000, next, path_at(5 * 533_000)),
                        PaceChange::None,
                        "{what}: above the pace it cut only the up-probe raises"
                    );
                    assert_eq!(pacer.pace_bps, before, "{what}");
                }
                1 => {
                    let step = (cut as f64 * RECOVERY_STEP) as u64;
                    assert_eq!(paces, [step; 4], "{what}");
                }
                _ => assert_eq!(paces, [cut; 4], "{what}"),
            }
        }
    }

    /// §7.3: when a bottleneck run cuts a pace that a take-back reached, the paces kept up with from that pace up no
    /// longer bound the next take-back: the path no longer carries them. So each slowdown is taken back once, and a
    /// path that cuts what was taken back is taken back no higher than below it. On the simulator's `jitter30` (§16.4)
    /// runs cut paces that the take-back had set, and the take-back set them again.
    #[test]
    fn a_cut_of_a_taken_back_pace_is_taken_back_no_higher_than_below_it() {
        let before = 586_000_000;
        let quiet = |now: i64| PathState::Quiet {
            sent_at: now - 1_000,
        };
        let mut pacer = Pacer::new(0, 1400);
        pacer.pace_bps = before;
        pacer.on_sample(5, paced(460, before, 0), PathState::Quiet { sent_at: 4 });
        let mut at = 0;
        let mut cut_and_take_back = |pacer: &mut Pacer| {
            for _ in 0..3 {
                at += 10_000;
                pacer.on_sample(at, reading(330_000_000), PathState::Unsettled);
            }
            let mut paces = Vec::new();
            for _ in 0..6 {
                at += 533_000;
                pacer.on_sample(at, paced(460, pacer.pace_bps, 0), quiet(at));
                paces.push(pacer.pace_bps);
            }
            paces
        };
        let first = cut_and_take_back(&mut pacer);
        assert_eq!(first.last(), Some(&before), "{first:?}");
        let second = cut_and_take_back(&mut pacer);
        let below = first.iter().copied().filter(|pace| *pace < before).max();
        let below = below.expect("steps below the pace cut");
        assert_eq!(second.last(), Some(&below), "{first:?} then {second:?}");
    }

    /// §7.3: a cut is taken back no higher than the highest pace the path was seen to keep up with in the last
    /// KEPT_UP_HISTORY, and not at all when it kept up with none above the pace it was cut to, or only longer ago. A
    /// pace that the up-probe raised past the link reads less than the bottleneck ratio (1.25 × a link reads 1.25)
    /// and is never cut back from: on the simulator's 25 Mbps link, cut to 22.5 Mbps from the start pace, a step to
    /// 28 Mbps filled the link's queue until the attempt ended `loss_storm`.
    #[test]
    fn a_cut_is_taken_back_no_higher_than_the_path_kept_up_with() {
        let before = 586_000_000;
        let quiet = |now: i64| PathState::Quiet {
            sent_at: now - 1_000,
        };
        // When 469 Mbps was kept up with: just before the cut, or more than KEPT_UP_HISTORY before the first sample
        // that would take it back.
        let long_ago = 533_000 - KEPT_UP_HISTORY - 1;
        for (kept_up_at, last) in [(Some(2_000), 469_000_000), (Some(long_ago), 0), (None, 0)] {
            // Its frame was sent 1 ms before its sample came, at the pace the pacer started at.
            let mut pacer = Pacer::new(kept_up_at.unwrap_or(0).min(0) - 1_000, 1400);
            if let Some(at) = kept_up_at {
                let kept_up = 469_000_000;
                pacer.pace_bps = kept_up;
                pacer.on_sample(at, paced(460, kept_up, 0), quiet(at));
            }
            pacer.pace_bps = before;
            for at in [3_000, 4_000, 5_000] {
                pacer.on_sample(at, reading(330_000_000), PathState::Unsettled);
            }
            let cut = pacer.pace_bps;
            let mut paces = Vec::new();
            for step in 1..=4 {
                let now = step * 533_000;
                pacer.on_sample(now, paced(460, pacer.pace_bps, 0), quiet(now));
                paces.push(pacer.pace_bps);
            }
            let last = if last > 0 { last } else { cut };
            assert_eq!(paces[3], last, "kept up at {kept_up_at:?}: {paces:?}");
            assert!(
                paces.iter().all(|pace| *pace <= last),
                "kept up at {kept_up_at:?}: {paces:?}"
            );
        }
    }

    /// §7.3: receive spreads stretched by jitter alone (ratio far above 1.30, excess below 2 ms) never cut the pace.
    #[test]
    fn jitter_only_samples_never_cut() {
        let mut pacer = Pacer::new(0, 1400);
        for step in 0..500 {
            let sample = SpreadSample {
                shards: 8,
                recv_spread_us: 1_900 + (step % 3) as u32 * 50,
                send_spread_us: 250,
            };
            assert_eq!(
                pacer.on_sample(step * 8_333, sample, PathState::Unsettled),
                PaceChange::None,
                "step {step}"
            );
        }
        assert_eq!(
            pacer.pace_bps, PACE_START,
            "dirty windows do not raise either"
        );
        assert_eq!(pacer.constrained_until, i64::MIN);
    }

    /// §7.3: a real 100 Mbps bottleneck's excess grows with the frame, so small frames are no evidence and large
    /// frames cut the pace to 0.9 × the capacity.
    #[test]
    fn a_real_bottleneck_still_cuts_once_its_excess_is_measurable() {
        let mut pacer = Pacer::new(0, 1400);
        let small = over_link(16, 100_000_000);
        assert!(small.recv_spread_us - small.send_spread_us < 2_000);
        for step in 0..10 {
            assert_eq!(
                pacer.on_sample(step * 10_000, small, PathState::Unsettled),
                PaceChange::None
            );
        }
        let large = over_link(64, 100_000_000);
        assert!(large.recv_spread_us - large.send_spread_us >= 2_000);
        assert_eq!(
            pacer.on_sample(200_000, large, PathState::Unsettled),
            PaceChange::None
        );
        assert_eq!(
            pacer.on_sample(210_000, large, PathState::Unsettled),
            PaceChange::None
        );
        assert_eq!(
            pacer.on_sample(220_000, large, PathState::Unsettled),
            PaceChange::Cut {
                pace_before_bps: PACE_START
            }
        );
        assert!(
            (89_000_000..=91_000_000).contains(&pacer.pace_bps),
            "{}",
            pacer.pace_bps
        );
    }

    /// §7.3, §7.7: only a cut that leaves the pace below CONSTRAINED_BELOW_PACE marks the path constrained.
    #[test]
    fn a_cut_constrains_only_below_one_hundred_fifty_megabits() {
        for (link_bps, constrained) in [
            (170_000_000, false),
            (167_000_000, false),
            (166_000_000, true),
            (100_000_000, true),
        ] {
            let mut pacer = Pacer::new(0, 1400);
            let sample = over_link(200, link_bps);
            for step in 0..3 {
                pacer.on_sample(step * 10_000, sample, PathState::Unsettled);
            }
            assert!(pacer.pace_bps < PACE_START, "{link_bps}: cut");
            assert_eq!(
                pacer.pace_bps < CONSTRAINED_BELOW_PACE,
                constrained,
                "{link_bps}: pace {}",
                pacer.pace_bps
            );
            assert_eq!(
                pacer.constrained_until > 20_000,
                constrained,
                "{link_bps}: pace {}",
                pacer.pace_bps
            );
        }
    }

    #[test]
    fn sender_limited_samples_never_lower_the_pace() {
        let mut pacer = Pacer::new(0, 1400);
        for step in 0..1000 {
            let sample = SpreadSample {
                shards: 32,
                recv_spread_us: 1000,
                send_spread_us: 1000,
            };
            let change = pacer.on_sample(step * 16_000, sample, PathState::Unsettled);
            assert!(!matches!(change, PaceChange::Cut { .. }));
            assert!(pacer.pace_bps >= PACE_START);
        }
        assert_eq!(
            pacer.pace_bps, PACE_MAX_LAN,
            "up-probes raise the pace to the maximum"
        );
    }

    /// Feeds `per_window` samples every 2 s window for `windows` windows, from `start`; returns the pace changes.
    fn feed(
        pacer: &mut Pacer,
        start: i64,
        windows: i64,
        per_window: i64,
        mut sample: impl FnMut(i64) -> SpreadSample,
    ) -> Vec<PaceChange> {
        let spacing = PROBE_WINDOW / per_window;
        (0..windows * per_window)
            .map(|step| {
                let at = start + (step + 1) * spacing;
                pacer.on_sample(at, sample(step), PathState::Unsettled)
            })
            .collect()
    }

    /// A frame of `shards` sent at `pace_bps` (bursts of 16 back to back) that arrived `excess_us` later than sent.
    fn paced(shards: u16, pace_bps: u64, excess_us: u32) -> SpreadSample {
        let bursts = (shards as u64 - 1) / BURST_SHARDS as u64;
        let send = bursts * BURST_SHARDS as u64 * 1400 * 8 * 1_000_000 / pace_bps;
        SpreadSample {
            shards,
            recv_spread_us: send as u32 + excess_us,
            send_spread_us: send as u32,
        }
    }

    /// §7.3 round 6: a single-burst sample's spreads are the send loop against the link's serialization, not the pace
    /// against capacity. Read above 1.10 in 27 % of connected-send samples, they neither count nor spoil a window.
    #[test]
    fn single_burst_samples_neither_count_nor_spoil_the_probe() {
        let mut pacer = Pacer::new(0, 1400);
        let single = SpreadSample {
            shards: BURST_SHARDS as u16,
            recv_spread_us: 400,
            send_spread_us: 150,
        };
        let changes = feed(&mut pacer, 0, 1, 40, |_| single);
        assert!(changes.iter().all(|change| *change == PaceChange::None));
        assert_eq!(
            pacer.pace_bps, PACE_START,
            "single bursts alone never raise"
        );
        let changes = feed(&mut pacer, PROBE_WINDOW, 2, 40, |step| {
            if step % 4 == 0 {
                paced(48, PACE_START, 0)
            } else {
                single
            }
        });
        assert!(changes.contains(&PaceChange::Raised), "{changes:?}");
        assert!(pacer.pace_bps > PACE_START);
    }

    /// §7.3 round 6: a multi-burst sample above 1.10 spoils its window only with an excess of PROBE_EXCESS_MIN, so
    /// jitter of the measured size (connected sends: excess p90 256 µs) lets the pace climb to PACE_MAX.
    #[test]
    fn jitter_below_the_probe_excess_floor_lets_the_pace_reach_the_ceiling() {
        let mut pacer = Pacer::new(0, 1400);
        let jitter = [0, 60, 120, 256, 300, (PROBE_EXCESS_MIN - 1) as u32];
        feed(&mut pacer, 0, 6, 50, |step| {
            let excess = jitter[step as usize % jitter.len()];
            paced(17 + (step % 4) as u16 * 16, PACE_START, excess)
        });
        assert_eq!(pacer.pace_bps, PACE_MAX_LAN);
    }

    /// §7.3 round 6: sparse content (a full-screen text change every 533 ms, nothing else counted) puts only four
    /// samples in a 2 s window. A clean window then stays open until its fifth sample instead of restarting empty,
    /// so the pace still climbs, one step per window.
    #[test]
    fn a_clean_window_short_of_samples_stays_open_until_it_has_enough() {
        let mut pacer = Pacer::new(0, 1400);
        let change = paced(460, PACE_START, 0);
        let mut raised_at = Vec::new();
        for step in 1..=40 {
            let at = step * 533_000;
            if pacer.on_sample(at, change, PathState::Unsettled) == PaceChange::Raised {
                raised_at.push(at);
            }
        }
        assert_eq!(raised_at.first(), Some(&(5 * 533_000)), "{raised_at:?}");
        assert!(
            raised_at
                .windows(2)
                .all(|pair| pair[1] - pair[0] == 5 * 533_000),
            "{raised_at:?}"
        );
        assert_eq!(pacer.pace_bps, PACE_MAX_LAN);
    }

    /// A dirty window still restarts at PROBE_WINDOW, so one spoiled sample never holds the pace for longer.
    #[test]
    fn a_spoiled_window_restarts_on_time() {
        let mut pacer = Pacer::new(0, 1400);
        let over = paced(48, PACE_START, 2 * PROBE_EXCESS_MIN as u32);
        assert_eq!(
            pacer.on_sample(100_000, over, PathState::Unsettled),
            PaceChange::None
        );
        let clean = paced(460, PACE_START, 0);
        let mut changes = Vec::new();
        for step in 1..=12 {
            changes.push(pacer.on_sample(100_000 + step * 400_000, clean, PathState::Unsettled));
        }
        // The dirty window closes at 2.1 s; the next one holds five samples by 4.1 s.
        assert_eq!(
            changes.iter().position(|c| *c == PaceChange::Raised),
            Some(9)
        );
    }

    /// §7.3 round 6: a pace above capacity still shows on a large frame (its excess grows with the frame) and keeps
    /// its window from raising the pace, without cutting it.
    #[test]
    fn a_large_frame_over_capacity_still_spoils_the_window() {
        let mut pacer = Pacer::new(0, 1400);
        let capacity = 600_000_000u64;
        pacer.pace_bps = 750_000_000;
        // 478 shards at 750 Mbps over a 600 Mbps link: ratio 1.25, excess about 1.8 ms.
        let bits = 477 * 1400 * 8;
        let over = SpreadSample {
            shards: 478,
            recv_spread_us: (bits * 1_000_000 / capacity) as u32,
            send_spread_us: (bits * 1_000_000 / 750_000_000) as u32,
        };
        assert!(over.recv_spread_us as i64 - over.send_spread_us as i64 >= PROBE_EXCESS_MIN);
        let changes = feed(&mut pacer, 0, 3, 40, |step| {
            if step % 10 == 0 {
                over
            } else {
                paced(32, 750_000_000, 0)
            }
        });
        assert!(
            changes.iter().all(|change| *change == PaceChange::None),
            "{changes:?}"
        );
        assert_eq!(pacer.pace_bps, 750_000_000);
    }

    /// §7.3: frames of two bursts at 10 Mbps on a link far faster, that 10 ms of jitter bunched (excess from -3 to
    /// 10 ms, capacities read 9-17 Mbps). The jitter alone no longer spoils the windows, so the pace climbs; a large
    /// frame sent 1.25 × over capacity, whose excess grows with it far past the jitter, still spoils each window.
    #[test]
    fn on_a_jittery_path_a_large_frame_over_capacity_still_spoils_the_window() {
        let pace = 10_000_000;
        let bunched = |step: i64| {
            let excess = [-3_000, 10_000, 2_000, 6_000, -1_000, 8_000, 0, 4_000];
            let sent = paced(24, pace, 0);
            SpreadSample {
                recv_spread_us: (sent.recv_spread_us as i64 + excess[step as usize % excess.len()])
                    as u32,
                ..sent
            }
        };
        let mut jittery = Pacer::new(0, 1400);
        jittery.pace_bps = pace;
        let changes = feed(&mut jittery, 0, 6, 8, bunched);
        assert!(changes.contains(&PaceChange::Raised), "{changes:?}");

        let mut over = Pacer::new(0, 1400);
        over.pace_bps = pace;
        let send = paced(400, pace, 0).send_spread_us;
        let large = paced(400, pace, send / 4);
        let changes = feed(&mut over, 0, 6, 8, |step| {
            if step % 8 == 7 {
                large
            } else {
                bunched(step)
            }
        });
        assert!(
            changes.iter().all(|change| *change == PaceChange::None),
            "{changes:?}"
        );
        assert_eq!(over.pace_bps, pace);
    }

    /// §7.3: behind an 8 Mbps bottleneck, small frames' excess spreads widely with their size (its serialization of
    /// 8 to 48 shards), while every one of them reads the link's rate. That is no jitter: their bottleneck samples
    /// hold the up-probe's window back as before, and the clean large frames between them never raise the pace.
    #[test]
    fn a_bottlenecks_own_serialization_is_no_jitter() {
        let mut pacer = Pacer::new(0, 1400);
        pacer.pace_min = QUALITY_PACE_MIN;
        pacer.pace_bps = 7_200_000;
        let changes = feed(&mut pacer, 0, 10, 8, |step| {
            if step % 3 == 0 {
                over_link(8 * (1 + (step / 3 % 6) as u16), 8_000_000)
            } else {
                paced(200, 7_200_000, 0)
            }
        });
        assert!(
            changes.iter().all(|change| *change == PaceChange::None),
            "{changes:?}"
        );
        assert_eq!(pacer.pace_bps, 7_200_000);
    }

    #[test]
    fn overflow_cuts_at_most_once_per_window() {
        let mut pacer = Pacer::new(0, 1200);
        assert_eq!(pacer.pace_bps, PACE_START);
        assert!(!pacer.on_overflow(0));
        assert!(!pacer.on_overflow(10));
        assert!(pacer.on_overflow(20));
        assert_eq!(pacer.pace_bps, 240_000_000);
        for at in 30..33 {
            assert!(!pacer.on_overflow(at));
        }
        assert!(!pacer.on_overflow(119_000));
        assert!(!pacer.on_overflow(119_500));
        assert!(pacer.on_overflow(121_000));
        let mut floor = Pacer::new(0, 1200);
        for round in 0..200 {
            for step in 0..3 {
                floor.on_overflow(round * 200_000 + step);
            }
        }
        assert_eq!(floor.pace_bps, PACE_MIN);
    }

    /// §6.5: whatever the pace, a second carries at most AVERAGE_RATE_BPS (200 Mbps) and the
    /// bucket's AVERAGE_BUCKET_BITS (20 Mbit), and a pace above the cap is held to it.
    #[test]
    fn average_rate_cap_applies_after_pacing() {
        let mut pacer = Pacer::new(0, 1400);
        pacer.pace_bps = 2_000_000_000;
        let mut now = 0;
        let mut sent = 0usize;
        while now < 1_000_000 {
            let at = pacer.ready_at(now, 1400);
            now = at;
            pacer.on_sent(now, 1400);
            sent += 1400;
        }
        let bits = sent as f64 * 8.0;
        assert!(
            bits <= AVERAGE_RATE_BPS as f64 + AVERAGE_BUCKET_BITS as f64 + 11_200.0,
            "{bits}"
        );
        assert!(
            bits >= AVERAGE_RATE_BPS as f64,
            "held to the cap, not below it: {bits}"
        );
    }

    /// AUDIO's bytes leave the average-rate bucket at once (the Direct audio design, §4.5). While the bucket holds
    /// them the video beside them is paced exactly as without them; with video at the highest pace the two
    /// together stay within the cap, and a debit the bucket cannot cover is refused at once and takes nothing.
    #[test]
    fn audio_debits_the_bucket_without_waiting_and_without_moving_the_pace() {
        let (mut with_audio, mut without) = (Pacer::new(0, 1400), Pacer::new(0, 1400));
        with_audio.pace_bps = PACE_MIN;
        without.pace_bps = PACE_MIN;
        let mut now = 0;
        for step in 0..4000 {
            let at = with_audio.ready_at(now, 1400);
            assert_eq!(at, without.ready_at(now, 1400), "step {step}");
            with_audio.on_sent(at, 1400);
            without.on_sent(at, 1400);
            if step % 4 == 0 {
                assert!(with_audio.debit(at, 368), "step {step}");
            }
            now = at;
        }
        assert!(now > 2_000_000, "two seconds of video at {PACE_MIN}: {now}");

        let mut pacer = Pacer::new(0, 1400);
        pacer.pace_bps = 2_000_000_000;
        let (mut now, mut next_audio) = (0, 0);
        let (mut sent, mut refused) = (0usize, 0);
        while now < 1_000_000 {
            if now >= next_audio {
                next_audio += 10_000;
                pacer.refill(now);
                let before = pacer.bucket_bits;
                if pacer.debit(now, 368) {
                    sent += 368;
                } else {
                    refused += 1;
                    assert_eq!(pacer.bucket_bits, before, "a refused debit takes nothing");
                }
            }
            now = pacer.ready_at(now, 1400);
            pacer.on_sent(now, 1400);
            sent += 1400;
        }
        let bits = sent as f64 * 8.0;
        assert!(
            bits <= AVERAGE_RATE_BPS as f64 + AVERAGE_BUCKET_BITS as f64 + 11_200.0,
            "{bits}"
        );
        // Drain the bucket to empty with one more burst and verify a debit it cannot cover is refused
        // at once and leaves the bucket untouched.
        while pacer.bucket_bits >= 368.0 * 8.0 {
            pacer.on_sent(now, 1400);
        }
        let before = pacer.bucket_bits;
        assert!(!pacer.debit(now, 368), "an empty bucket refuses audio");
        assert_eq!(pacer.bucket_bits, before, "a refused debit takes nothing");
        let _ = refused;
    }

    /// Direct v2 ECN CE: cancels quiet take-back and restarts the up-probe on the first CE RTT
    /// without trimming pace yet; trims pace on 2+ consecutive CE RTTs while `pace_bps > target_bps`
    /// (and never below `target_bps` or after a clean RTT resets the streak).
    #[test]
    fn on_ecn_ce_cancels_takeback_restarts_probe_and_trims_after_two_rtts() {
        let mut pacer = Pacer::new(0, 1400);
        pacer.pace_bps = 200_000_000;
        pacer.recover_to = Some(300_000_000);
        pacer.probe_samples = 4;
        // First CE RTT: cancels take-back and restarts probe, does not trim yet.
        assert!(!pacer.on_ecn_ce(500_000, 0.2, 50_000_000));
        assert_eq!(pacer.recover_to, None);
        assert_eq!(pacer.probe_samples, 0);
        assert_eq!(pacer.probe_start, 500_000);
        assert_eq!(pacer.pace_bps, 200_000_000);

        // Clean RTT resets the consecutive CE streak.
        pacer.on_ecn_clean();
        assert!(!pacer.on_ecn_ce(520_000, 0.2, 50_000_000));
        assert_eq!(pacer.pace_bps, 200_000_000);

        // Second consecutive CE RTT while pace_bps > target_bps trims proportionally (factor = 0.9).
        assert!(pacer.on_ecn_ce(540_000, 0.2, 50_000_000));
        assert_eq!(pacer.pace_bps, 180_000_000);

        // Never trims when pace_bps <= target_bps.
        pacer.pace_bps = 50_000_000;
        assert!(!pacer.on_ecn_ce(560_000, 0.4, 50_000_000));
        assert_eq!(pacer.pace_bps, 50_000_000);
    }

    /// Cellular/low-rate pacer upgrades: `seed_pace` lowers startup pace before feedback,
    /// burst size scales down to 2-4 shards below 30 Mbps, a single severe multi-burst overflow
    /// sample (>2.5x ratio, >=10 ms excess) cuts pace immediately without waiting 3 frames,
    /// and `AUDIO_BUCKET_RESERVE` keeps `debit()` working under sustained video load.
    #[test]
    fn low_rate_burst_scaling_emergency_cut_and_audio_reserve() {
        let mut pacer = Pacer::new(0, 1200);
        pacer.pace_min = QUALITY_PACE_MIN;
        pacer.seed_pace(0, 24_000_000);
        assert_eq!(pacer.pace_bps, 24_000_000);
        // Below 30 Mbps burst limit scales to 2-4 shards instead of 16.
        assert!((2..=4).contains(&pacer.burst_shards_limit(1200)));
        pacer.pace_bps = 4_000_000;
        assert_eq!(pacer.burst_shards_limit(1200), LOW_RATE_BURST_MIN_SHARDS);

        // 1-sample emergency overflow cut: 40 Mbps pace hitting a 4 Mbps link with queue-overflow loss.
        let mut emergency = Pacer::new(0, 1200);
        emergency.pace_min = QUALITY_PACE_MIN;
        emergency.seed_pace(0, 40_000_000);
        let sample = SpreadSample {
            shards: 25,
            send_spread_us: 6_000,
            recv_spread_us: 60_000,
        };
        // A single lossless jitter spike must NOT cut in 1 sample.
        assert_eq!(
            emergency.on_sample(100_000, sample, PathState::Unsettled),
            PaceChange::None
        );
        // Queue-overflow loss (`loss_scaled = true`) cuts in 1 sample.
        let mut overflow = Pacer::new(0, 1200);
        overflow.pace_min = QUALITY_PACE_MIN;
        overflow.seed_pace(0, 40_000_000);
        let change = overflow.on_sample_with_overflow(100_000, sample, PathState::Unsettled, true);
        assert!(matches!(
            change,
            PaceChange::Cut {
                pace_before_bps: 40_000_000
            }
        ));
        assert!(
            overflow.pace_bps < 5_000_000,
            "1-sample emergency cut should converge near 0.9 * 3.84 Mbps, got {}",
            overflow.pace_bps
        );

        // Video `ready_at` must stop before draining AUDIO_BUCKET_RESERVE so `debit()` succeeds.
        let mut reserve = Pacer::new(0, 1400);
        reserve.bucket_bits = AUDIO_BUCKET_RESERVE + 4_000.0;
        assert!(
            reserve.ready_at(0, 1400) > 0,
            "video must wait rather than consume AUDIO_BUCKET_RESERVE"
        );
        assert!(
            reserve.debit(0, 368),
            "audio debit must still succeed from AUDIO_BUCKET_RESERVE"
        );
    }

    /// Small 4-shard P-frames (~4.5 KB on 1-4 Mbps links) drive bottleneck cuts while 3-shard
    /// samples below `PACER_MIN_SAMPLE_SHARDS` are ignored.
    #[test]
    fn four_shard_samples_drive_bottleneck_detection_on_low_bitrate_links() {
        let mut pacer = Pacer::new(0, 1200);
        pacer.pace_min = QUALITY_PACE_MIN;
        pacer.seed_pace(0, 20_000_000);
        // 3 shards (< PACER_MIN_SAMPLE_SHARDS = 4) must be ignored.
        let too_small = SpreadSample {
            shards: 3,
            send_spread_us: 1_000,
            recv_spread_us: 12_000,
        };
        for i in 0..5 {
            assert_eq!(
                pacer.on_sample(i * 20_000, too_small, PathState::Unsettled),
                PaceChange::None
            );
        }
        assert_eq!(pacer.pace_bps, 20_000_000);

        // 4 shards (~3.6 KB, 3 inter-shard gaps = 28,800 bits over 14,400 us => 2 Mbps) must cut after 3 samples.
        let low_rate = SpreadSample {
            shards: 4,
            send_spread_us: 1_500,
            recv_spread_us: 14_400,
        };
        assert_eq!(
            pacer.on_sample(200_000, low_rate, PathState::Unsettled),
            PaceChange::None
        );
        assert_eq!(
            pacer.on_sample(220_000, low_rate, PathState::Unsettled),
            PaceChange::None
        );
        let cut = pacer.on_sample(240_000, low_rate, PathState::Unsettled);
        assert!(matches!(
            cut,
            PaceChange::Cut {
                pace_before_bps: 20_000_000
            }
        ));
        assert!(
            pacer.pace_bps < 2_500_000,
            "4-shard bottleneck samples should cut pace near 1.8 Mbps, got {}",
            pacer.pace_bps
        );

        // M1: once pace is low (< 30 Mbps, multi_burst = 2), clean 4–7 shard multi-burst samples
        // must drive up-probe / quiet take-back rather than trapping pace at ~1.8 Mbps forever.
        let low_pace = pacer.pace_bps;
        let clean_small = SpreadSample {
            shards: 5,
            send_spread_us: 16_000,
            recv_spread_us: 16_000,
        };
        let mut raised = false;
        let mut t = 300_000i64;
        for _ in 0..8 {
            t += 400_000;
            if pacer.on_sample(
                t,
                clean_small,
                PathState::Quiet {
                    sent_at: t - 20_000,
                },
            ) == PaceChange::Raised
            {
                raised = true;
                break;
            }
        }
        assert!(
            raised && pacer.pace_bps > low_pace,
            "clean 4-7 shard frames at low pace must raise pace via up-probe/take-back: before={low_pace} after={}",
            pacer.pace_bps
        );
    }

    #[test]
    fn small_samples_at_low_pace_do_not_clear_large_bottleneck_streak() {
        let mut pacer = Pacer::new(0, 1400);
        pacer.pace_min = QUALITY_PACE_MIN;
        pacer.seed_pace(0, 14_243_994);
        assert_eq!(pacer.multi_burst_threshold(), LOW_RATE_BURST_MIN_SHARDS);

        let large_over = SpreadSample {
            shards: 31,
            send_spread_us: 21_158,
            recv_spread_us: 42_000,
        };
        let small_unscaled = SpreadSample {
            shards: 7,
            send_spread_us: 7_860,
            recv_spread_us: 8_400,
        };
        assert_eq!(
            pacer.on_sample(100_000, large_over, PathState::Unsettled),
            PaceChange::None
        );
        assert_eq!(
            pacer.on_sample(150_000, large_over, PathState::Unsettled),
            PaceChange::None
        );
        assert_eq!(
            pacer.on_sample(200_000, small_unscaled, PathState::Unsettled),
            PaceChange::None
        );
        let cut = pacer.on_sample(250_000, large_over, PathState::Unsettled);
        assert_eq!(
            cut,
            PaceChange::Cut {
                pace_before_bps: 14_243_994,
            },
            "interleaved 4-7 shard sample must not clear the >= 8 shard bottleneck streak"
        );
        assert!(
            pacer.pace_bps <= 7_500_000,
            "3rd >= 8 shard sample should cut pace to ~7.2 Mbps, got {}",
            pacer.pace_bps
        );
    }
}
