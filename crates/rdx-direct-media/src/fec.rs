//! Forward error correction (§7.2): Direct's ratio table and the loss level that picks r. The Reed-Solomon block
//! itself (one per frame) is the packet core's.

use std::collections::VecDeque;

#[cfg(any(test, feature = "sim"))]
pub(crate) use rdx_datagram::fec::{encode_parity, reconstruct};
pub(crate) use rdx_datagram::fec::{RsDecoder, RsEncoder};

use crate::consts::{
    ADAPTIVE_FEC_MAX_SRTT_US, FEC_HISTORY, FEC_MIN_EXPECTED, FEC_WINDOW, MAX_M, MAX_SHARDS,
    MIN_CADENCE_INTERVAL, MIN_M, MS, NACK_MARGIN, NACK_WAIT_CAP, NACK_WAIT_MAX,
    REASSEMBLY_FRAMES_MAX, REASSEMBLY_NACK_HEADROOM, REORDER_GRACE, REORDER_GRACE_MAX, SECOND,
};

/// r from p_level (§7.2 table).
fn table_ratio(p_level: f64) -> f64 {
    if p_level < 0.001 {
        0.10
    } else if p_level < 0.01 {
        0.20
    } else if p_level < 0.03 {
        0.30
    } else {
        0.50
    }
}

/// The ratio for one frame: KEY frames r ≥ 0.30; non-key frames with k > 200 r ≤ 0.20 unless p_level ≥ 1 %.
pub(crate) fn frame_ratio(p_level: f64, key: bool, k: usize) -> f64 {
    let ratio = table_ratio(p_level);
    if key {
        ratio.max(0.30)
    } else if k > 200 && p_level < 0.01 {
        ratio.min(0.20)
    } else {
        ratio
    }
}

/// m = max(2, ceil(k × r)), clamped to 1024 and to k + m ≤ 4096.
pub(crate) fn parity_count(k: usize, ratio: f64) -> usize {
    let wanted = ((k as f64) * ratio).ceil() as usize;
    wanted.clamp(MIN_M, MAX_M).min(MAX_SHARDS.saturating_sub(k))
}

/// Negotiated adaptive FEC parity count: when `allow_zero && ratio <= 0.0` on a clean NACK path,
/// uses `m = 0` for `k > 2` and keeps `m = 1` for tiny `k <= 2` frames; otherwise uses [`parity_count`].
pub(crate) fn adaptive_parity_count(k: usize, ratio: f64, allow_zero: bool) -> usize {
    if allow_zero && ratio <= 0.0 {
        if k <= 2 {
            1.min(MAX_SHARDS.saturating_sub(k))
        } else {
            0
        }
    } else {
        parity_count(k, ratio)
    }
}

/// Whether 1-round NACK repair (`srtt + jitter + reorder margin + NACK_MARGIN`) fits inside both
/// `ADAPTIVE_FEC_MAX_SRTT_US` and the receiver's maximum frame-retention horizon at
/// `frame_interval_us`. Adaptive FEC may drop non-key parity to `m = 0` only when this holds so
/// high-fps WAN links never disable FEC when NACK cannot survive frame-slot eviction.
pub(crate) fn adaptive_zero_fec_fits_nack_horizon(
    srtt_us: i64,
    jitter_us: i64,
    frame_interval_us: i64,
) -> bool {
    if !(0..=ADAPTIVE_FEC_MAX_SRTT_US).contains(&srtt_us) {
        return false;
    }
    let jitter = jitter_us.max(0);
    let interval = frame_interval_us.clamp(MIN_CADENCE_INTERVAL, SECOND);
    let reorder_margin = (REORDER_GRACE + jitter).clamp(REORDER_GRACE, REORDER_GRACE_MAX);
    let expected_repair = srtt_us
        .saturating_add(jitter)
        .saturating_add(reorder_margin)
        .saturating_add(NACK_MARGIN);
    let retention_frames = REASSEMBLY_FRAMES_MAX.saturating_sub(REASSEMBLY_NACK_HEADROOM) as i64;
    let horizon = retention_frames.saturating_mul(interval);
    let nack_cap = (2 * srtt_us + 50 * MS).clamp(NACK_WAIT_MAX, NACK_WAIT_CAP);
    expected_repair <= horizon && expected_repair <= nack_cap
}

/// p_level: the largest pre-FEC shard loss of the 200 ms windows in the last 10 s, from cumulative FEEDBACK counts.
#[derive(Debug, Default)]
pub(crate) struct LossLevel {
    window: Option<Window>,
    history: VecDeque<(i64, f64)>,
    /// The shards the last FEEDBACK counted as expected and not received, since the attempt's start.
    missing: i64,
}

#[derive(Debug, Clone, Copy)]
struct Window {
    start: i64,
    base_received: u32,
    base_expected: u32,
    received: u32,
    expected: u32,
}

impl Window {
    fn loss(&self) -> Option<f64> {
        let expected = self.expected.wrapping_sub(self.base_expected) as u64;
        let received = self.received.wrapping_sub(self.base_received) as u64;
        (expected >= FEC_MIN_EXPECTED)
            .then(|| 1.0 - (received.min(expected) as f64 / expected as f64))
    }
}

impl LossLevel {
    /// The cumulative shard counts of a FEEDBACK at `now`; whether they show a shard lost since the last FEEDBACK.
    pub fn on_feedback(&mut self, now: i64, shards_received: u32, shards_expected: u32) -> bool {
        let fresh = Window {
            start: now,
            base_received: shards_received,
            base_expected: shards_expected,
            received: shards_received,
            expected: shards_expected,
        };
        // The viewer counts a frame's shards once it is complete or given up, and a given-up frame's late shards as
        // they come, so the shards missing grow only when one is lost. A window of fewer than FEC_MIN_EXPECTED
        // expected shards is left out of p_level, but not out of this.
        let missing = shards_expected.wrapping_sub(shards_received) as i32 as i64;
        let has_lost = missing > self.missing;
        self.missing = missing;
        let window = self.window.get_or_insert(fresh);
        window.received = shards_received;
        window.expected = shards_expected;
        if now - window.start >= FEC_WINDOW {
            if let Some(loss) = window.loss() {
                self.history.push_back((now, loss));
            }
            self.window = Some(fresh);
        }
        while self
            .history
            .front()
            .is_some_and(|(at, _)| now - at > FEC_HISTORY)
        {
            self.history.pop_front();
        }
        has_lost
    }

    pub fn p_level(&self, now: i64) -> f64 {
        self.loss_since(now - FEC_HISTORY)
    }

    /// The largest window loss among windows that closed at or after `since`, plus the open window.
    pub fn loss_since(&self, since: i64) -> f64 {
        let closed = self
            .history
            .iter()
            .filter(|(at, _)| *at >= since)
            .map(|(_, loss)| *loss);
        let open = self.window.and_then(|window| window.loss());
        closed.chain(open).fold(0.0, f64::max)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::consts::{MS, SECOND};

    #[test]
    fn ratio_table_and_frame_rules() {
        assert_eq!(frame_ratio(0.0, false, 10), 0.10);
        assert_eq!(frame_ratio(0.005, false, 10), 0.20);
        assert_eq!(frame_ratio(0.02, false, 10), 0.30);
        assert_eq!(frame_ratio(0.03, false, 10), 0.50);
        assert_eq!(frame_ratio(0.0, true, 10), 0.30, "key frames r >= 0.30");
        assert_eq!(frame_ratio(0.05, true, 10), 0.50);
        assert_eq!(frame_ratio(0.005, false, 201), 0.20);
        assert_eq!(
            frame_ratio(0.02, false, 201),
            0.30,
            "loss >= 1 % lifts the large-frame cap"
        );
        assert_eq!(frame_ratio(0.05, false, 201), 0.50);
    }

    #[test]
    fn parity_counts_are_clamped() {
        assert_eq!(parity_count(1, 0.10), 2);
        assert_eq!(parity_count(45, 0.10), 5);
        assert_eq!(parity_count(45, 0.30), 14);
        assert_eq!(parity_count(3000, 0.50), 1024);
        assert_eq!(parity_count(3072, 0.50), 1024);
    }

    #[test]
    fn loss_level_rises_within_a_window_and_falls_after_ten_seconds() {
        let mut level = LossLevel::default();
        let (mut received, mut expected) = (0u32, 0u32);
        let mut now = 0;
        level.on_feedback(now, received, expected);
        for _ in 0..10 {
            now += 20 * MS;
            expected += 100;
            received += 95;
            level.on_feedback(now, received, expected);
        }
        assert!((level.p_level(now) - 0.05).abs() < 1e-9);
        for _ in 0..600 {
            now += 20 * MS;
            expected += 100;
            received += 100;
            level.on_feedback(now, received, expected);
            if now < 10 * SECOND {
                assert!(level.p_level(now) > 0.04, "decrease waits 10 s");
            }
        }
        assert_eq!(level.p_level(now), 0.0);
        let mut sparse = LossLevel::default();
        sparse.on_feedback(0, 0, 0);
        sparse.on_feedback(250 * MS, 10, 40);
        assert_eq!(
            sparse.p_level(250 * MS),
            0.0,
            "windows with < 50 expected shards are ignored"
        );
    }

    /// §7.3: a shard lost shows in the FEEDBACK that counts it, however few shards its window expected, while p_level
    /// leaves out a window of fewer than FEC_MIN_EXPECTED; a late shard of a lost frame is no new loss, and the counts
    /// start at the attempt's start, so a first FEEDBACK that lacks shards shows them lost.
    #[test]
    fn a_lost_shard_shows_however_sparse_its_window() {
        let mut level = LossLevel::default();
        assert!(!level.on_feedback(0, 0, 0));
        assert!(!level.on_feedback(250 * MS, 40, 40));
        assert!(level.on_feedback(500 * MS, 49, 50), "one of 10 lost");
        assert_eq!(level.p_level(500 * MS), 0.0, "a window of 10 expected");
        assert!(!level.on_feedback(750 * MS, 50, 50), "its late shard");
        assert!(!level.on_feedback(1_000 * MS, 60, 60));
        assert!(!level.on_feedback(1_250 * MS, 60, 60), "nothing new");
        let mut first = LossLevel::default();
        assert!(
            first.on_feedback(0, 10, 12),
            "lost before the first FEEDBACK"
        );
    }
}
