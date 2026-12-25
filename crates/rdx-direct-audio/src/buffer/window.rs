//! The two things the buffer measures without a shared clock (§6.1, §6.2): the jitter
//! window, and when the device's calls happen on the viewer's clock.

use crate::{AUDIO_JITTER_MARGIN_MS, AUDIO_JITTER_WINDOW_MS};

/// Frames the window remembers: its 10 s at 100 a second, and room to spare.
const ENTRIES: usize = 1024;
/// Baseline clock-offset window (`min_transit` stability): 10 s.
const WINDOW_US: i64 = AUDIO_JITTER_WINDOW_MS as i64 * 1000;
/// Fast p95 jitter window (2.5 s) so transient Wi-Fi/cellular spikes collapse 4× faster instead
/// of pinning playout delay high for 10 s.
const FAST_WINDOW_US: i64 = 2_500_000;
/// Until the window holds a second of frames, the target is the start value.
const START_ENTRIES: usize = 100;
/// Equivalent 1 s warmup for 20 ms low-data streams (50 frames spanning >= 1 s).
const START_ENTRIES_20MS: usize = 50;
const START_SPAN_US: i64 = 1_000_000;

/// Arrival less capture of each frame in the last 10 s of arrivals. `min_transit` tracks the full
/// 10 s baseline so clock offset cancels stably, while `p95` tracks the fast 2.5 s window so
/// playout delay decays quickly once a jitter burst ends.
pub(crate) struct Window {
    arrival_us: [i64; ENTRIES],
    transit_us: [i64; ENTRIES],
    len: usize,
    next: usize,
    scratch: [i64; ENTRIES],
    newest_us: Option<i64>,
    is_dirty: bool,
    /// From the last refresh: whether warmup completed, the smallest transit, d's p95.
    ready: bool,
    min_transit_us: Option<i64>,
    p95_us: i64,
}

impl Window {
    pub(crate) fn new() -> Box<Self> {
        Box::new(Self {
            arrival_us: [0; ENTRIES],
            transit_us: [0; ENTRIES],
            len: 0,
            next: 0,
            scratch: [0; ENTRIES],
            newest_us: None,
            is_dirty: false,
            ready: false,
            min_transit_us: None,
            p95_us: 0,
        })
    }

    pub(crate) fn add(&mut self, arrival_us: i64, capture_us: i64) {
        self.arrival_us[self.next] = arrival_us;
        self.transit_us[self.next] = arrival_us.saturating_sub(capture_us);
        self.next = (self.next + 1) % ENTRIES;
        self.len = (self.len + 1).min(ENTRIES);
        self.newest_us = Some(
            self.newest_us
                .map_or(arrival_us, |newest| newest.max(arrival_us)),
        );
        self.is_dirty = true;
    }

    /// The window's time: its newest arrival.
    pub(crate) fn now_us(&self) -> Option<i64> {
        self.newest_us
    }

    /// Takes in what was added since the last refresh: keeps a 10 s baseline for `min_transit`
    /// and computes `p95 = min(p95_10s, p95_2.5s)` so transient jitter spikes collapse 4× faster
    /// once the link calms while isolated stalls/old-attempt bursts do not over-inflate the
    /// short window beyond the 10 s spec. Linear in the window, without allocating.
    pub(crate) fn refresh(&mut self) {
        let Some(newest_us) = self.newest_us.filter(|_| self.is_dirty) else {
            return;
        };
        self.is_dirty = false;
        let base_from_us = newest_us.saturating_sub(WINDOW_US);
        let fast_from_us = newest_us.saturating_sub(FAST_WINDOW_US);
        let mut base_count = 0usize;
        let mut min_transit: Option<i64> = None;
        let mut oldest_arrival: Option<i64> = None;
        for index in 0..self.len {
            let arrival = self.arrival_us[index];
            if arrival >= base_from_us {
                let transit = self.transit_us[index];
                self.scratch[base_count] = transit;
                base_count += 1;
                min_transit = Some(min_transit.map_or(transit, |m| m.min(transit)));
                oldest_arrival = Some(oldest_arrival.map_or(arrival, |o| o.min(arrival)));
            }
        }
        let (Some(min), true) = (min_transit, base_count > 0) else {
            return;
        };
        let base_rank = (95 * base_count).div_ceil(100) - 1;
        let (_, p95_base_raw, _) = self.scratch[..base_count].select_nth_unstable(base_rank);
        let p95_base = p95_base_raw.saturating_sub(min);

        let mut fast_count = 0usize;
        for index in 0..self.len {
            if self.arrival_us[index] >= fast_from_us {
                self.scratch[fast_count] = self.transit_us[index];
                fast_count += 1;
            }
        }
        let p95_fast = if fast_count > 0 {
            let fast_rank = (95 * fast_count).div_ceil(100) - 1;
            let (_, p95_fast_raw, _) = self.scratch[..fast_count].select_nth_unstable(fast_rank);
            p95_fast_raw.saturating_sub(min)
        } else {
            p95_base
        };
        self.p95_us = p95_base.min(p95_fast);
        self.min_transit_us = Some(min);
        let span_us = oldest_arrival.map_or(0, |oldest| newest_us.saturating_sub(oldest));
        self.ready = base_count >= START_ENTRIES
            || (base_count >= START_ENTRIES_20MS && span_us >= START_SPAN_US);
    }

    pub(crate) fn min_transit_us(&self) -> Option<i64> {
        self.min_transit_us
    }

    /// p95 of d plus the margin, once the window holds a second of frames; `start_us` before.
    pub(crate) fn wanted_us(&self, start_us: i64) -> i64 {
        if !self.ready {
            start_us
        } else {
            self.p95_us
                .saturating_add(i64::from(AUDIO_JITTER_MARGIN_MS) * 1000)
        }
    }
}

/// How long before its output time the device calls, on the viewer's clock: the smallest
/// gap between a call's output time and the newest arrival it found, over this second and
/// the one before. A frame found by a call arrived before it, so the gap is never below the
/// true lead and comes within a fraction of a millisecond of it as arrivals fall just before
/// calls; it overstates rather than understates, which errs to a larger buffer. Seconds are
/// counted in output frames, so a change of device is followed within two.
pub(crate) struct Lead {
    seconds: [Option<i64>; 2],
    second_start: u64,
}

const SECOND_PAIRS: u64 = crate::SAMPLE_RATE as u64;

impl Lead {
    pub(crate) fn new() -> Self {
        Self {
            seconds: [None; 2],
            second_start: 0,
        }
    }

    pub(crate) fn roll(&mut self, clock: u64) {
        if clock.saturating_sub(self.second_start) >= SECOND_PAIRS {
            self.seconds = [None, self.seconds[0]];
            self.second_start = clock;
        }
    }

    pub(crate) fn note(&mut self, lead_us: i64) {
        self.seconds[0] = Some(self.seconds[0].map_or(lead_us, |lead| lead.min(lead_us)));
    }

    pub(crate) fn get(&self) -> Option<i64> {
        self.seconds.iter().flatten().copied().min()
    }
}
