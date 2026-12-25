//! How much parity a frame gets on a relayed path (§7.1): a step from the pre-FEC shard loss over 10 s of FEEDBACK,
//! rising at once and falling one step after 5 s, key frames one step up, and one step more for 3 s after a burst.
//! Pure: FEEDBACK's cumulative counts and the host's clock in µs come in, `m` goes out.

use std::collections::VecDeque;

use rdx_datagram::{MAX_M, MAX_SHARDS, MIN_M};

const SECOND: u64 = 1_000_000;
/// The window L is read over.
const LOSS_WINDOW: u64 = 10 * SECOND;
/// Full-rate shard floor for rapid adaptation on short windows (< 4 s).
const LEAST_EXPECTED: u64 = 500;
/// Cadence-aware shard floor once the 10 s window has matured (>= 8 s), so small-frame low-fps
/// streams (e.g. 15 fps × 3 shards = 450/10 s) do not stay pinned at `START_STEP = 1`.
const LEAST_EXPECTED_FLOOR: u64 = 150;
const MATURE_WINDOW_START: u64 = 4 * SECOND;
const MATURE_WINDOW_FULL: u64 = 8 * SECOND;
/// How long L sits in a lower step before r falls one.
const FALL_AFTER: u64 = 5 * SECOND;
/// A burst window, the shards it must expect, and how long its raise lasts.
const BURST_WINDOW: u64 = 200_000;
const BURST_LEAST_EXPECTED: u64 = 50;
const BURST_HOLD: u64 = 3 * SECOND;

/// The tops of the steps in parts per million of loss, and each step's r for non-key and key frames in per mille.
const STEP_TOPS_PPM: [u64; 4] = [2_000, 10_000, 20_000, 50_000];
const NON_KEY_PERMILLE: [u64; 5] = [50, 100, 150, 250, 400];
const KEY_PERMILLE: [u64; 5] = [100, 150, 250, 400, 500];
/// An attempt starts on the second step until L is read.
const START_STEP: usize = 1;

/// One applied FEEDBACK's cumulative counts.
#[derive(Debug, Clone, Copy)]
struct Sample {
    at: u64,
    received: u32,
    expected: u32,
}

/// Loss in parts per million between two samples, and the shards expected between them; counts are cumulative u32
/// and wrap.
fn loss_between(older: Sample, newer: Sample) -> (u64, u64) {
    let expected = u64::from(newer.expected.wrapping_sub(older.expected));
    let received = u64::from(newer.received.wrapping_sub(older.received)).min(expected);
    let loss = (expected - received) * 1_000_000 / expected.max(1);
    (loss, expected)
}

fn min_expected(span: u64) -> u64 {
    if span <= MATURE_WINDOW_START {
        LEAST_EXPECTED
    } else if span >= MATURE_WINDOW_FULL {
        LEAST_EXPECTED_FLOOR
    } else {
        let elapsed = span - MATURE_WINDOW_START;
        let range = MATURE_WINDOW_FULL - MATURE_WINDOW_START;
        let drop = (LEAST_EXPECTED - LEAST_EXPECTED_FLOOR) * elapsed / range;
        LEAST_EXPECTED - drop
    }
}

fn step_of(loss_ppm: u64) -> usize {
    STEP_TOPS_PPM
        .iter()
        .position(|top| loss_ppm < *top)
        .unwrap_or(STEP_TOPS_PPM.len())
}

/// The parity rule of one attempt.
#[derive(Debug)]
pub struct Parity {
    samples: VecDeque<Sample>,
    step: usize,
    /// Since when L has sat below the current step.
    lower_since: Option<u64>,
    /// The loss over 10 s in ppm, once read.
    loss_ppm: Option<u64>,
    burst_start: Option<Sample>,
    burst_until: Option<u64>,
}

impl Default for Parity {
    fn default() -> Self {
        Self {
            samples: VecDeque::new(),
            step: START_STEP,
            lower_since: None,
            loss_ppm: None,
            burst_start: None,
            burst_until: None,
        }
    }
}

impl Parity {
    /// Takes an applied FEEDBACK's cumulative shards_received and shards_expected at `now`.
    pub fn feedback(&mut self, now: u64, shards_received: u32, shards_expected: u32) {
        let sample = Sample {
            at: now,
            received: shards_received,
            expected: shards_expected,
        };
        self.samples.push_back(sample);
        while self
            .samples
            .front()
            .is_some_and(|oldest| now.saturating_sub(oldest.at) > LOSS_WINDOW)
        {
            self.samples.pop_front();
        }
        self.read_level(now, sample);
        self.read_burst(now, sample);
    }

    fn read_level(&mut self, now: u64, newest: Sample) {
        let oldest = *self.samples.front().expect("the sample just pushed");
        let span = newest.at.saturating_sub(oldest.at);
        let (loss, expected) = loss_between(oldest, newest);
        if expected < min_expected(span) {
            return;
        }
        self.loss_ppm = Some(loss);
        let target = step_of(loss);
        if target >= self.step {
            self.step = target;
            self.lower_since = None;
            return;
        }
        let since = *self.lower_since.get_or_insert(now);
        if now.saturating_sub(since) >= FALL_AFTER {
            self.step -= 1;
            self.lower_since = (target < self.step).then_some(now);
        }
    }

    fn read_burst(&mut self, now: u64, newest: Sample) {
        let start = *self.burst_start.get_or_insert(newest);
        if now.saturating_sub(start.at) < BURST_WINDOW {
            return;
        }
        self.burst_start = Some(newest);
        let (loss, expected) = loss_between(start, newest);
        let bar = 30_000u64.max(3 * self.loss_ppm.unwrap_or(0));
        if expected >= BURST_LEAST_EXPECTED && loss >= bar {
            self.burst_until = Some(now.saturating_add(BURST_HOLD));
        }
    }

    fn effective_step(&self, now: u64) -> usize {
        let burst = self.burst_until.is_some_and(|until| now < until);
        self.step + usize::from(burst)
    }

    /// r in per mille for a frame at `now`; key frames one step up (§7.1).
    pub fn ratio_permille(&self, now: u64, key: bool) -> u64 {
        let step = self.effective_step(now);
        if key {
            KEY_PERMILLE[step.min(KEY_PERMILLE.len() - 1)]
        } else {
            NON_KEY_PERMILLE[step.min(NON_KEY_PERMILLE.len() - 1)]
        }
    }

    /// m for a frame of `k` data shards: max(2, ⌈k × r⌉), at most 1024 and k + m ≤ 4096.
    pub fn parity_shards(&self, now: u64, k: usize, key: bool) -> usize {
        let wanted = (k as u64 * self.ratio_permille(now, key)).div_ceil(1000) as usize;
        wanted.clamp(MIN_M, MAX_M).min(MAX_SHARDS.saturating_sub(k))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: u64 = 1_000;

    /// FEEDBACKs every `every` µs from `from` for `span`, each expecting `per` shards with `lost_ppm` of them lost.
    struct Feed {
        parity: Parity,
        received: u32,
        expected: u32,
        carry: u64,
    }

    impl Feed {
        fn new() -> Self {
            Self {
                parity: Parity::default(),
                received: 0,
                expected: 0,
                carry: 0,
            }
        }

        fn one(&mut self, at: u64, per: u32, lost_ppm: u64) {
            self.expected = self.expected.wrapping_add(per);
            self.carry += u64::from(per) * lost_ppm;
            let lost = (self.carry / 1_000_000) as u32;
            self.carry %= 1_000_000;
            self.received = self.received.wrapping_add(per - lost);
            self.parity.feedback(at, self.received, self.expected);
        }

        fn run(&mut self, from: u64, span: u64, every: u64, per: u32, lost_ppm: u64) {
            for at in (from..from + span).step_by(every as usize) {
                self.one(at, per, lost_ppm);
            }
        }
    }

    /// §7.1's table, the start and the floor: an attempt starts on 0.10 (keys 0.15); at each step m is
    /// max(2, ⌈k × r⌉) for §7.2's 50 KB frame (k 46) and key frame (k 728).
    #[test]
    fn each_step_gives_the_table_s_parity() {
        let fresh = Parity::default();
        assert_eq!(fresh.parity_shards(0, 46, false), 5, "the start step: 0.10");
        assert_eq!(
            fresh.parity_shards(0, 46, true),
            7,
            "keys one step up: 0.15"
        );
        assert_eq!(fresh.parity_shards(0, 5, false), 2, "m is at least 2");
        assert_eq!(fresh.parity_shards(0, 4000, true), 96, "k + m ≤ 4096");
        for (lost_ppm, non_key, key) in [
            (0, 3, 73),
            (5_000, 5, 110),
            (15_000, 7, 182),
            (40_000, 12, 292),
            (100_000, 19, 364),
        ] {
            let mut feed = Feed::new();
            // Steady loss for 11 s: a rise is at once and the start's one fall comes 5 s after the first reading.
            feed.run(0, 11 * SECOND, 100 * MS, 1000, lost_ppm);
            let now = 11 * SECOND;
            assert_eq!(
                feed.parity.parity_shards(now, 46, false),
                non_key,
                "loss {lost_ppm} ppm"
            );
            assert_eq!(
                feed.parity.parity_shards(now, 728, true),
                key,
                "loss {lost_ppm} ppm"
            );
        }
    }

    /// Truly sparse windows (< 150 shards over 10 s, or < 500 shards over a short < 4 s window)
    /// leave the step unchanged, while a matured small-frame stream (15 fps × 3 shards = 450/10 s)
    /// adapts cleanly down to step 0 on 0% loss and up on real loss instead of staying pinned at
    /// `START_STEP = 1`.
    #[test]
    fn too_few_shards_leave_the_step_where_it_is() {
        // 100 shards over 10 s (< 150 floor): stays pinned at START_STEP = 1 (100 permille).
        let mut sparse = Feed::new();
        sparse.run(0, 10 * SECOND, 100 * MS, 1, 200_000);
        assert_eq!(sparse.parity.ratio_permille(10 * SECOND, false), 100);

        // 400 shards in 2 s (< 500 fast-window floor): does not overreact during startup.
        let mut short = Feed::new();
        short.run(0, 2 * SECOND, 100 * MS, 20, 200_000);
        assert_eq!(short.parity.ratio_permille(2 * SECOND, false), 100);

        // 15 fps × 3 shards/frame = 45 shards/s (450 shards/10 s) on a lossless link must fall
        // from START_STEP (100 permille) to step 0 (50 permille) instead of staying pinned forever.
        let mut low_fps_clean = Feed::new();
        low_fps_clean.run(0, 16 * SECOND, 200 * MS, 9, 0);
        assert_eq!(
            low_fps_clean.parity.ratio_permille(16 * SECOND, false),
            50,
            "15 fps x 3 shards lossless stream must step down to 50 permille"
        );

        // Same 15 fps × 3 shards cadence under 6% loss steps up once matured.
        let mut low_fps_loss = Feed::new();
        low_fps_loss.run(0, 10 * SECOND, 200 * MS, 9, 60_000);
        assert_eq!(
            low_fps_loss.parity.ratio_permille(10 * SECOND, false),
            400,
            "15 fps x 3 shards lossy stream must step up once matured"
        );
    }

    /// Rising is at once; falling is one step at a time, each after L sat lower for 5 s, so a clean path that
    /// follows heavy loss steps down no faster than one step every 5 s, to the bottom.
    #[test]
    fn the_step_rises_at_once_and_falls_one_step_each_5_s() {
        let mut feed = Feed::new();
        feed.run(0, SECOND, 100 * MS, 1000, 100_000);
        assert_eq!(
            feed.parity.ratio_permille(SECOND, false),
            400,
            "the top step at once"
        );
        let mut changes = Vec::new();
        let mut last = 400;
        for at in (SECOND..40 * SECOND).step_by((100 * MS) as usize) {
            feed.one(at, 1000, 0);
            let now = feed.parity.ratio_permille(at, false);
            if now != last {
                changes.push((at, last, now));
                last = now;
            }
        }
        let steps: Vec<(u64, u64)> = changes.iter().map(|(_, from, to)| (*from, *to)).collect();
        assert_eq!(
            steps,
            [(400, 250), (250, 150), (150, 100), (100, 50)],
            "one step at a time"
        );
        for pair in changes.windows(2) {
            assert!(pair[1].0 - pair[0].0 >= FALL_AFTER, "{changes:?}");
        }
        assert!(changes[0].0 >= SECOND + FALL_AFTER, "{changes:?}");
    }

    /// A 200 ms window losing max(3 %, 3 × L) raises r one step for 3 s from that window, and only one step.
    #[test]
    fn a_burst_raises_one_step_for_3_s() {
        let mut feed = Feed::new();
        // FEEDBACK every 200 ms, so each closes a window; clean for 11 s settles the bottom step.
        feed.run(0, 11 * SECOND, 200 * MS, 5000, 0);
        let mut at = 11 * SECOND;
        assert_eq!(feed.parity.ratio_permille(at, false), 50);
        feed.one(at, 5000, 50_000);
        assert_eq!(
            feed.parity.step, 0,
            "250 lost of 250,000 over 10 s: still the bottom step"
        );
        assert_eq!(
            feed.parity.ratio_permille(at, false),
            100,
            "one step up for the burst"
        );
        assert_eq!(feed.parity.ratio_permille(at, true), 150);
        assert_eq!(feed.parity.ratio_permille(at + 3 * SECOND - 1, false), 100);
        assert_eq!(
            feed.parity.ratio_permille(at + 3 * SECOND, false),
            50,
            "3 s from the window"
        );
        // Under the bar (2 %): no raise.
        at += 3 * SECOND;
        feed.run(at - 2800 * MS, 2800 * MS, 200 * MS, 5000, 0);
        feed.one(at, 5000, 20_000);
        assert_eq!(feed.parity.ratio_permille(at, false), 50);
        // Bursts back to back raise one step, never two.
        for burst in 1..=3 {
            feed.one(at + burst * 200 * MS, 1000, 35_000);
        }
        let later = at + 600 * MS;
        assert_eq!(feed.parity.step, 0);
        assert_eq!(feed.parity.ratio_permille(later, false), 100);
    }

    #[test]
    fn non_monotonic_feedback_and_oversized_k_do_not_underflow() {
        let mut parity = Parity::default();
        parity.feedback(10 * SECOND, 0, 0);
        parity.feedback(11 * SECOND, 600, 600);
        // Non-monotonic timestamp older than `lower_since` / `burst_start` must not underflow.
        parity.feedback(9 * SECOND, 1200, 1200);
        assert_eq!(parity.parity_shards(11 * SECOND, MAX_SHARDS + 1, false), 0);
    }
}
