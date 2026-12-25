//! The capacity estimate the host paces a datagram frame's shards at (§8.3 of
//! `docs/superpowers/specs/2026-11-18-guest-datagram-lane-design.md`): RDX Direct's bottleneck rule
//! and up-probe (`docs/direct.md` §7.3), on FEEDBACK's spread samples, and nothing of Direct's
//! later refinements (the path's jitter J, judged loss, taking a cut back). It is never the
//! picture's target: an 800 KB repaint leaves at the estimate, about 32 ms at PACE_START, where at
//! a 24 Mbit/s target it would take about 270 ms. Times are the host's clock in µs.

use std::time::Duration;

use rdx_guest::datagram::SpreadSample;

pub(super) const PACE_START: u64 = 200_000_000;
/// Absolute cellular pacing floor: 0.5 Mbit/s so narrow links are never blasted at 20+ Mbit/s.
pub(super) const PACE_MIN: u64 = 500_000;
/// The relay's ceiling per pipe (§11.4).
pub(super) const PACE_MAX: u64 = 200_000_000;
/// A sample of fewer shards measures nothing.
const SAMPLE_SHARDS: u16 = 8;
/// Only samples of more than one burst count toward the up-probe on fast paths.
const PROBE_SHARDS: u16 = 16;
const BOTTLENECK_RATIO_PERMILLE: u64 = 1300;
const BOTTLENECK_EXCESS_US: i64 = 2_000;
const BOTTLENECK_RUN: usize = 3;
/// A run's capacities agree within this, and a raise is at most this step (per mille).
const STEP_PERMILLE: u64 = 1250;
const MEASURED_PERMILLE: u64 = 900;
const PROBE_RATIO_PERMILLE: u64 = 1100;
/// Minimum excess spread before an up-probe window is considered spoiled; scales upward with
/// `2 * jitter_us` so Starlink/WAN jitter (~7 ms) never spoils clean 2 s probe windows.
const PROBE_EXCESS_US: i64 = 2_000;
const PROBE_WINDOW_US: u64 = 2_000_000;
const PROBE_SAMPLES: u32 = 5;

/// Scales the per-tick shard burst with the current capacity estimate so cellular links (<10 Mbit/s)
/// pace 2–4 shards (~2.3–4.6 KB) instead of blasting 16-shard (~18.4 KB) tail-drop microbursts.
pub(super) fn burst_shards(pace_bps: u64) -> usize {
    if pace_bps < 2_000_000 {
        2
    } else if pace_bps < 5_000_000 {
        3
    } else if pace_bps < 10_000_000 {
        4
    } else if pace_bps < 25_000_000 {
        8
    } else {
        rdx_guest::datagram::BURST_SHARDS
    }
}

/// An up-probe window: since when, how many counted samples, and whether one spoiled it.
struct Window {
    started: u64,
    counted: u32,
    is_spoiled: bool,
}

/// One attempt's pace_bps.
pub(super) struct Capacity {
    pace_bps: u64,
    least_bps: u64,
    is_measured: bool,
    run: Vec<u64>,
    window: Option<Window>,
    /// Clean-OWD time-based recovery window `(started_us, clean_count)` for stepping `pace_bps`
    /// back up toward ceiling when frames are too small (`<= 8` shards) for spread probes.
    clean_window: Option<(u64, u32)>,
}

impl Default for Capacity {
    fn default() -> Self {
        Self {
            pace_bps: PACE_START,
            least_bps: PACE_START,
            is_measured: false,
            run: Vec::with_capacity(BOTTLENECK_RUN),
            window: None,
            clean_window: None,
        }
    }
}

impl Capacity {
    /// Seeds a new datagram attempt from the session's current `pace.rate()` / `PathSeed` instead
    /// of blasting frame 0 at 200 Mbit/s on cellular links.
    pub(super) fn seeded(rate_bps: u64) -> Self {
        let start = rate_bps.saturating_mul(2).clamp(PACE_MIN, PACE_START);
        Self {
            pace_bps: start,
            least_bps: start,
            ..Self::default()
        }
    }

    /// Lifts/resets a crushed estimate when entering Manual mode or raising Manual's bitrate cap,
    /// so Manual presets (`SharpText`, `Native`, etc.) never stay serialized at a stale Auto cap.
    pub(super) fn lift_for_manual(&mut self, floor_bps: u64, user_cap_bps: Option<u64>) {
        let target = match user_cap_bps {
            Some(cap) => cap
                .saturating_mul(2)
                .max(floor_bps.saturating_mul(2))
                .clamp(PACE_MIN, PACE_START),
            None => PACE_START,
        };
        self.is_measured = false;
        self.run.clear();
        self.window = None;
        self.clean_window = None;
        if target > self.pace_bps {
            self.pace_bps = target;
        }
    }

    /// Tracks `pace.rate()` downward before bottleneck spread samples have locked onto the link,
    /// keeping unmeasured pacing within `max(rate * 1.5, PACE_MIN)` on narrow cellular paths.
    pub(super) fn track_rate(&mut self, rate_bps: u64) {
        if self.is_measured {
            return;
        }
        let target = (rate_bps.saturating_mul(3) / 2).clamp(PACE_MIN, PACE_MAX);
        if target < self.pace_bps {
            self.set(target);
        }
    }

    pub(super) fn pace_bps(&self) -> u64 {
        self.pace_bps
    }

    /// The least pace_bps this attempt reached.
    pub(super) fn least_bps(&self) -> u64 {
        self.least_bps
    }

    /// How long after a burst of `bytes` starts the next may start.
    pub(super) fn gap(&self, bytes: usize) -> Duration {
        let nanos = (bytes as u128) * 8 * 1_000_000_000 / u128::from(self.pace_bps.max(1));
        Duration::from_nanos(u64::try_from(nanos).unwrap_or(u64::MAX))
    }

    /// One FEEDBACK's spread sample, of an attempt whose datagrams are `size` bytes, under
    /// measured path jitter `jitter_us`, at `now`. Returns `false` if this sample indicated a
    /// bottleneck or spoiled an up-probe window.
    pub(super) fn sample(
        &mut self,
        sample: SpreadSample,
        size: u16,
        jitter_us: u64,
        now: u64,
    ) -> bool {
        if sample.shards < SAMPLE_SHARDS || sample.recv_spread_us == 0 {
            return true;
        }
        let recv = u64::from(sample.recv_spread_us);
        let send = u64::from(sample.send_spread_us).max(1);
        let ratio = recv * 1000 / send;
        let excess = i64::from(sample.recv_spread_us) - i64::from(sample.send_spread_us);
        let jitter_excess = i64::try_from(jitter_us.saturating_mul(2)).unwrap_or(i64::MAX);
        let bottleneck_excess = BOTTLENECK_EXCESS_US.max(jitter_excess);
        let probe_excess = PROBE_EXCESS_US.max(jitter_excess);
        let capacity = (u64::from(sample.shards) - 1) * u64::from(size) * 8 * 1_000_000 / recv;
        let is_bottleneck = ratio > BOTTLENECK_RATIO_PERMILLE && excess >= bottleneck_excess;
        if !is_bottleneck {
            self.run.clear();
        } else {
            self.run.push(capacity);
            if self.run.len() == BOTTLENECK_RUN {
                self.is_measured = true;
                self.cut();
                self.window = Some(Window::new(now));
                self.clean_window = None;
                return false;
            }
        }
        let min_probe_shards =
            (burst_shards(self.pace_bps) as u16 + 1).clamp(SAMPLE_SHARDS, PROBE_SHARDS + 1);
        let mut is_spoiled = is_bottleneck;
        if sample.shards >= min_probe_shards {
            is_spoiled = ratio > PROBE_RATIO_PERMILLE && excess >= probe_excess;
            self.probe(is_spoiled, now);
        }
        !is_spoiled
    }

    /// Time-based clean-OWD recovery: when `pace_bps` is below `ceiling_bps` and FEEDBACK reports
    /// a clean OWD queue with zero recent loss, step `pace_bps` upward by [`STEP_PERMILLE`] each
    /// [`PROBE_WINDOW_US`] (after at least [`PROBE_SAMPLES`] clean feedbacks), breaking the
    /// `<= 8`-shard deadlock where spread probes never run.
    pub(super) fn observe_clean_feedback(&mut self, is_clean: bool, ceiling_bps: u64, now: u64) {
        if !is_clean {
            self.clean_window = None;
            return;
        }
        let ceiling = ceiling_bps.clamp(PACE_MIN, PACE_MAX);
        if self.pace_bps >= ceiling {
            self.clean_window = None;
            return;
        }
        let (started, counted) = self.clean_window.get_or_insert((now, 0));
        *counted = counted.saturating_add(1);
        if now.saturating_sub(*started) < PROBE_WINDOW_US || *counted < PROBE_SAMPLES {
            return;
        }
        let raised = (self.pace_bps * STEP_PERMILLE / 1000).min(ceiling);
        self.clean_window = Some((now, 0));
        self.window = Some(Window::new(now));
        if raised > self.pace_bps {
            self.set(raised);
        }
    }

    /// Three bottleneck samples in a row: down to 0.9 × their median, or up by one step at most
    /// when all three agree.
    fn cut(&mut self) {
        let mut run = std::mem::take(&mut self.run);
        run.sort_unstable();
        let estimate = run[BOTTLENECK_RUN / 2];
        let measured = (estimate * MEASURED_PERMILLE / 1000).clamp(PACE_MIN, PACE_MAX);
        if measured < self.pace_bps {
            self.set(measured);
        } else if run.iter().all(|capacity| agrees(*capacity, estimate)) {
            self.set(measured.min(self.pace_bps * STEP_PERMILLE / 1000));
        }
        run.clear();
        self.run = run;
    }

    fn probe(&mut self, is_spoiled: bool, now: u64) {
        let window = self.window.get_or_insert_with(|| Window::new(now));
        window.counted += 1;
        window.is_spoiled |= is_spoiled;
        if now.saturating_sub(window.started) < PROBE_WINDOW_US {
            return;
        }
        if window.is_spoiled {
            *window = Window::new(now);
        } else if window.counted >= PROBE_SAMPLES {
            *window = Window::new(now);
            self.clean_window = Some((now, 0));
            self.set(self.pace_bps * STEP_PERMILLE / 1000);
        }
    }

    fn set(&mut self, pace_bps: u64) {
        self.pace_bps = pace_bps.clamp(PACE_MIN, PACE_MAX);
        self.least_bps = self.least_bps.min(self.pace_bps);
    }
}

impl Window {
    fn new(now: u64) -> Self {
        Self {
            started: now,
            counted: 0,
            is_spoiled: false,
        }
    }
}

fn agrees(capacity: u64, estimate: u64) -> bool {
    capacity * 1000 <= estimate * STEP_PERMILLE && estimate * 1000 <= capacity * STEP_PERMILLE
}

#[cfg(test)]
mod tests {
    use super::*;

    const SIZE: u16 = 1148;

    /// A sample of `shards` received over `recv` µs, sent over `send` µs.
    fn spread(shards: u16, recv: u32, send: u32) -> SpreadSample {
        SpreadSample {
            frame: 1,
            shards,
            recv_spread_us: recv,
            send_spread_us: send,
        }
    }

    /// The receive spread that reads `mbps` for a sample of `shards`.
    fn recv_at(shards: u16, mbps: u64) -> u32 {
        ((u64::from(shards) - 1) * u64::from(SIZE) * 8 / mbps) as u32
    }

    /// An 800 KB key frame's shards leave at pace_bps, which no video rate enters: about 37 ms at
    /// PACE_START, and in proportion after a bottleneck cut (§8.3, B7).
    #[test]
    fn a_large_repaint_leaves_at_the_capacity_estimate() {
        let shards = (800_000_usize + 16).div_ceil(1100) * 110 / 100;
        let leaving = |capacity: &Capacity| {
            (0..shards.div_ceil(16))
                .map(|_| capacity.gap(16 * usize::from(SIZE)))
                .sum::<Duration>()
        };
        let mut capacity = Capacity::default();
        assert!(leaving(&capacity) < Duration::from_millis(40));
        for _ in 0..BOTTLENECK_RUN {
            capacity.sample(spread(64, recv_at(64, 50), 3_000), SIZE, 0, 0);
        }
        assert_eq!(capacity.pace_bps() / 1_000_000, 45);
        let slower = leaving(&capacity);
        assert!(
            slower > Duration::from_millis(150) && slower < Duration::from_millis(175),
            "{slower:?}"
        );
    }

    /// Direct's bottleneck rule: three bottleneck samples in a row cut to 0.9 × their median, any
    /// other sample breaks the run, and a run that would raise raises one step at most and only
    /// when its capacities agree.
    #[test]
    fn three_bottleneck_samples_in_a_row_move_the_pace_and_no_fewer() {
        let bottleneck = |mbps| spread(64, recv_at(64, mbps), 1_000);
        // (samples, the pace after them, in Mbit/s)
        let cases: [(&[SpreadSample], u64); 4] = [
            (&[bottleneck(50), bottleneck(60), bottleneck(40)], 45),
            (
                &[
                    bottleneck(50),
                    bottleneck(50),
                    spread(64, 1_000, 1_000),
                    bottleneck(50),
                ],
                200,
            ),
            (
                &[
                    bottleneck(30),
                    bottleneck(30),
                    bottleneck(30),
                    bottleneck(60),
                    bottleneck(60),
                    bottleneck(60),
                ],
                33,
            ),
            (
                &[
                    bottleneck(30),
                    bottleneck(30),
                    bottleneck(30),
                    bottleneck(40),
                    bottleneck(60),
                    bottleneck(90),
                ],
                27,
            ),
        ];
        for (samples, mbps) in cases {
            let mut capacity = Capacity::default();
            for sample in samples {
                capacity.sample(*sample, SIZE, 0, 0);
            }
            assert_eq!(capacity.pace_bps() / 1_000_000, mbps, "{samples:?}");
        }
    }

    /// The up-probe raises one step after a clean window of at least 2 s with five counted
    /// samples; one spoiled sample, or fewer than five, raises nothing.
    #[test]
    fn a_clean_probe_window_raises_the_pace_one_step() {
        // (the samples' receive spread over a 10 ms send spread, how many, whether it rises)
        for (recv, count, rises) in [
            (10_000, 5_u64, true),
            (12_500, 5, false),
            (10_000, 4, false),
        ] {
            let mut capacity = Capacity::default();
            for _ in 0..BOTTLENECK_RUN {
                capacity.sample(spread(64, recv_at(64, 50), 1_000), SIZE, 0, 0);
            }
            let cut = capacity.pace_bps();
            for at in 1..=count {
                let now = at * PROBE_WINDOW_US / count;
                capacity.sample(spread(32, recv, 10_000), SIZE, 0, now);
            }
            let raised = cut * STEP_PERMILLE / 1000;
            assert_eq!(capacity.pace_bps() == raised, rises, "{recv} µs, {count}");
            assert_eq!(capacity.least_bps(), cut);
        }
    }

    /// Cellular links seed from pace/PathSeed instead of 200 Mbit/s, track downward to the 0.5
    /// Mbit/s floor, cut below 20 Mbit/s on narrow bottlenecks, and scale burst size to 2–4 shards
    /// below 10 Mbit/s.
    #[test]
    fn cellular_links_seed_from_pace_reach_half_mbps_and_scale_bursts() {
        let mut cap = Capacity::seeded(1_000_000);
        assert_eq!(cap.pace_bps(), 2_000_000);
        assert_eq!(burst_shards(cap.pace_bps()), 3);

        // Tracking a lower pace rate before spread samples arrive cuts pacing down to 1.5x rate.
        cap.track_rate(500_000);
        assert_eq!(cap.pace_bps(), 750_000);
        assert_eq!(burst_shards(cap.pace_bps()), 2);

        // Bottleneck samples at 1 Mbit/s cut to 0.9 Mbit/s (below the old 20 Mbit/s floor).
        let mut measured = Capacity::seeded(4_000_000);
        assert_eq!(burst_shards(measured.pace_bps()), 4);
        for _ in 0..BOTTLENECK_RUN {
            measured.sample(spread(16, recv_at(16, 1), 1_000), SIZE, 0, 0);
        }
        assert!(
            measured.pace_bps() >= PACE_MIN && measured.pace_bps() <= 1_000_000,
            "narrow bottleneck paced at {}",
            measured.pace_bps()
        );
        assert_eq!(burst_shards(measured.pace_bps()), 2);
        assert_eq!(burst_shards(25_000_000), rdx_guest::datagram::BURST_SHARDS);
    }

    /// Starlink regression (#196 Rank #2): 6.8 ms measured jitter and `<= 8`-shard frames recover
    /// cleanly from a crushed 0.915 Mbps estimate instead of deadlocking forever, while genuine
    /// congestion (unclean OWD or spread excess past `2 * jitter_us`) holds/cuts pacing; Manual
    /// lift resets a crushed estimate so 90 KB camera pans never serialize across 650+ ms.
    #[test]
    fn starlink_jitter_and_small_frames_recover_and_manual_lifts_crushed_capacity() {
        const STARLINK_JITTER_US: u64 = 6_800;

        // 1. Crush Capacity to ~0.9 Mbps (matching the 0.915 Mbps Starlink incident).
        let mut cap = Capacity::default();
        for _ in 0..BOTTLENECK_RUN {
            cap.sample(
                spread(16, recv_at(16, 1), 1_000),
                SIZE,
                STARLINK_JITTER_US,
                0,
            );
        }
        let crushed = cap.pace_bps();
        assert!(
            (PACE_MIN..=1_000_000).contains(&crushed),
            "expected crushed estimate near 0.9 Mbps, got {crushed}"
        );

        // 2. 8-shard frames with 6.8 ms Starlink jitter (+10 ms excess < 2*6.8 ms = 13.6 ms):
        // previously `8 > 8` was false AND 10 ms >> 400 µs spoiled every probe window.
        let mut now = 0u64;
        for _ in 0..10 {
            for _ in 0..PROBE_SAMPLES {
                now += PROBE_WINDOW_US / u64::from(PROBE_SAMPLES);
                let clean = cap.sample(spread(8, 12_000, 2_000), SIZE, STARLINK_JITTER_US, now);
                assert!(
                    clean,
                    "Starlink 10 ms jitter within 2*6.8 ms must not spoil probe"
                );
            }
        }
        assert!(
            cap.pace_bps() >= 8_000_000,
            "8-shard frames under 6.8 ms Starlink jitter must recover above 8 Mbps, stuck at {}",
            cap.pace_bps()
        );

        // 3. Even when frames are `< 8` shards (no spread samples at all), clean-OWD feedback
        // steps `pace_bps` back up toward `ceiling`, while unclean feedback halts recovery.
        let mut small = Capacity::default();
        for _ in 0..BOTTLENECK_RUN {
            small.sample(spread(16, recv_at(16, 1), 1_000), SIZE, 0, 0);
        }
        let ceiling = 24_000_000;
        let start_bps = small.pace_bps();
        // Negative control: unclean feedback never raises.
        for step in 1..=20u64 {
            small.observe_clean_feedback(false, ceiling, step * 500_000);
        }
        assert_eq!(small.pace_bps(), start_bps);
        // Clean OWD with zero loss steps up cleanly across 2 s windows toward ceiling.
        let mut t = 20_000_000u64;
        for _ in 0..16 {
            for _ in 0..PROBE_SAMPLES {
                t += PROBE_WINDOW_US / u64::from(PROBE_SAMPLES);
                small.observe_clean_feedback(true, ceiling, t);
            }
        }
        assert_eq!(small.pace_bps(), ceiling);

        // 4. Switching from crushed Auto to Manual SharpText (no user cap) lifts immediately to
        // PACE_START so a 90 KB camera-pan frame paces in < 10 ms instead of 650+ ms.
        let mut manual = Capacity::default();
        for _ in 0..BOTTLENECK_RUN {
            manual.sample(spread(16, recv_at(16, 1), 1_000), SIZE, 0, 0);
        }
        assert!(manual.gap(90_000) > Duration::from_millis(600));
        manual.lift_for_manual(12_000_000, None);
        assert_eq!(manual.pace_bps(), PACE_START);
        assert!(manual.gap(90_000) < Duration::from_millis(10));

        // With an explicit 16 Mbps user cap, Manual lifts to 32 Mbps (>= 2x cap, 16-shard bursts).
        let mut capped = Capacity::default();
        for _ in 0..BOTTLENECK_RUN {
            capped.sample(spread(16, recv_at(16, 1), 1_000), SIZE, 0, 0);
        }
        capped.lift_for_manual(12_000_000, Some(16_000_000));
        assert_eq!(capped.pace_bps(), 32_000_000);
        assert_eq!(
            burst_shards(capped.pace_bps()),
            rdx_guest::datagram::BURST_SHARDS
        );
    }
}
