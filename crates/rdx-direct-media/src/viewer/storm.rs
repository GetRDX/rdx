//! The loss storm rule (§7.8), evaluated at each completed frame and each loss event.

use std::collections::VecDeque;

use crate::consts::{MS, STORM_MIN_ENTRIES, STORM_WINDOW, STORM_WINDOW_MAX};

/// Minimum loss-storm evaluation window for Direct v2 so brief Wi-Fi/cellular fades do not trip
/// single-window teardown before rate control and RPI can recover.
const STORM_WINDOW_MIN_V2: i64 = 500 * MS;

/// Result of evaluating a Direct v2 loss-storm sample.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StormV2 {
    /// Window meets the v2 storm threshold (start or continue storm timer; fail if elapsed).
    Storm,
    /// Too few entries in window A (`< STORM_MIN_ENTRIES`, e.g. under 15 fps step-down or
    /// collapsed unseen loss runs) while losses persist: preserve an active `storm_since` rather
    /// than resetting it to `None`.
    SparseLoss,
    /// Window shows healthy delivery (enough entries below threshold, or clean recovery at low
    /// fps): clear any active `storm_since`.
    Clear,
}

#[derive(Debug, Default)]
pub(crate) struct LossStorm {
    entries: VecDeque<(i64, bool)>,
}

impl LossStorm {
    fn counts(&mut self, now: i64, is_loss: bool, window: i64) -> (usize, usize, usize, usize) {
        self.entries.push_back((now, is_loss));
        while self
            .entries
            .front()
            .is_some_and(|(at, _)| now - at >= 2 * window)
        {
            self.entries.pop_front();
        }
        let (mut a, mut a_loss, mut b, mut b_loss) = (0usize, 0usize, 0usize, 0usize);
        for (at, is_loss) in &self.entries {
            if now - at < window {
                a += 1;
                a_loss += usize::from(*is_loss);
            } else {
                b += 1;
                b_loss += usize::from(*is_loss);
            }
        }
        (a, a_loss, b, b_loss)
    }

    fn evaluate(
        &mut self,
        now: i64,
        is_loss: bool,
        window: i64,
        severe_pct: usize,
        sustained_pct: usize,
    ) -> bool {
        let (a, a_loss, b, b_loss) = self.counts(now, is_loss, window);
        let severe = a >= STORM_MIN_ENTRIES && a_loss * 100 >= severe_pct * a;
        let sustained = a >= STORM_MIN_ENTRIES
            && b >= STORM_MIN_ENTRIES
            && a_loss * 100 >= sustained_pct * a
            && b_loss * 100 >= sustained_pct * b;
        severe || sustained
    }

    /// Direct v1 (§7.8): records a completed frame (`is_loss` false) or a loss event; true when the
    /// attempt must fail: window A (the last 250 ms) holds ≥ 8 entries with ≥ 30 % losses, or A and
    /// the 250 ms before (B) each hold ≥ 8 entries with ≥ 15 %.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn record(&mut self, now: i64, is_loss: bool) -> bool {
        self.evaluate(now, is_loss, STORM_WINDOW, 30, 15)
    }

    /// RTT-scaled softened loss-storm detector for Direct v2: uses a `[500 ms, 1.5 s]` evaluation
    /// window (`4 * srtt`) and raised `50%` single-window / `30%` sustained two-window thresholds
    /// so transient Wi-Fi/cellular loss bursts degrade and recover instead of tearing down, while
    /// returning [`StormV2::SparseLoss`] when 15 fps step-down or collapsed unseen losses drop
    /// entries below `STORM_MIN_ENTRIES` so an active `storm_since` is not prematurely cleared.
    pub fn record_v2(&mut self, now: i64, is_loss: bool, srtt_us: i64) -> StormV2 {
        let window = (4 * srtt_us).clamp(STORM_WINDOW_MIN_V2, STORM_WINDOW_MAX);
        let (a, a_loss, b, b_loss) = self.counts(now, is_loss, window);
        let severe = a >= STORM_MIN_ENTRIES && a_loss * 100 >= 50 * a;
        let sustained = a >= STORM_MIN_ENTRIES
            && b >= STORM_MIN_ENTRIES
            && a_loss * 100 >= 30 * a
            && b_loss * 100 >= 30 * b;
        if severe || sustained {
            return StormV2::Storm;
        }
        if a < STORM_MIN_ENTRIES {
            let total = a + b;
            let total_loss = a_loss + b_loss;
            let still_losing = a_loss > 0 && a_loss * 100 >= 30 * a;
            let combined_losing = total > 0 && total_loss * 100 >= 30 * total;
            if still_losing || (is_loss && combined_losing) {
                return StormV2::SparseLoss;
            }
            let clean_low_fps = a_loss == 0
                && (a >= 4 || (total >= STORM_MIN_ENTRIES && total_loss * 100 < 30 * total));
            if !clean_low_fps && (a_loss > 0 || total_loss * 100 >= 30 * total.max(1)) {
                return StormV2::SparseLoss;
            }
        }
        StormV2::Clear
    }

    #[cfg(test)]
    pub fn record_with_srtt(&mut self, now: i64, is_loss: bool, srtt_us: i64) -> bool {
        self.record_v2(now, is_loss, srtt_us) == StormV2::Storm
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::consts::MS;

    /// Feeds 60 fps entries where every `period`-th is a loss event; returns when the storm fired.
    fn run(period: usize, frames: usize) -> Option<i64> {
        let mut storm = LossStorm::default();
        (0..frames).find_map(|index| {
            let now = index as i64 * 16_667;
            storm
                .record(now, index % period == period - 1)
                .then_some(now)
        })
    }

    #[test]
    fn thirty_percent_fires_within_one_window() {
        let fired = run(3, 600).expect("33 % fires");
        assert!(fired <= STORM_WINDOW, "{fired}");
    }

    #[test]
    fn fifteen_percent_needs_two_windows() {
        let fired = run(5, 600).expect("20 % fires");
        assert!(
            fired > STORM_WINDOW && fired <= 2 * STORM_WINDOW + 20 * MS,
            "{fired}"
        );
    }

    #[test]
    fn ten_percent_and_sparse_windows_do_not_fire() {
        assert_eq!(run(10, 600), None);
        let mut storm = LossStorm::default();
        for index in 0..7 {
            assert!(
                !storm.record(index * 30 * MS, true),
                "fewer than 8 entries never fire"
            );
        }
    }

    #[test]
    fn v2_loss_storm_tolerates_transient_25_percent_loss_and_trips_on_severe_50_percent() {
        let mut mild = LossStorm::default();
        for index in 0..180 {
            let now = index as i64 * 16_667;
            assert!(
                !mild.record_with_srtt(now, index % 4 == 3, 50 * MS),
                "Direct v2 must survive 25% loss without tripping storm teardown"
            );
        }
        let mut severe = LossStorm::default();
        let tripped = (0..120).any(|index| {
            let now = index as i64 * 16_667;
            severe.record_with_srtt(now, index % 2 == 1, 50 * MS)
        });
        assert!(tripped, "Direct v2 must still detect sustained >=50% storm");
    }

    #[test]
    fn v2_loss_storm_preserves_sparse_loss_at_15fps_and_clears_on_clean_recovery() {
        let mut storm = LossStorm::default();
        // Enter storm at 60 fps (50% loss).
        let mut now = 0i64;
        let mut saw_storm = false;
        for i in 0..20 {
            now = i * 16_667;
            if storm.record_v2(now, i % 2 == 1, 20 * MS) == StormV2::Storm {
                saw_storm = true;
            }
        }
        assert!(saw_storm);

        // Step down to 15 fps (66.7 ms cadence -> 7 entries per 500 ms < STORM_MIN_ENTRIES = 8)
        // with continued 50% loss: must never emit Clear so `storm_since` is preserved.
        for i in 1..=30 {
            now += 66_667;
            let state = storm.record_v2(now, i % 2 == 1, 20 * MS);
            assert_ne!(
                state,
                StormV2::Clear,
                "15 fps step-down with persistent loss must not reset storm_since (step {i})"
            );
        }

        // Recover to clean 15 fps delivery -> clears once window A holds clean frames.
        let mut cleared = false;
        for _ in 0..10 {
            now += 66_667;
            if storm.record_v2(now, false, 20 * MS) == StormV2::Clear {
                cleared = true;
                break;
            }
        }
        assert!(cleared, "clean 15 fps recovery must clear storm_since");
    }
}
