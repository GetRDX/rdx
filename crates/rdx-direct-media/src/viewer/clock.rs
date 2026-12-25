//! Clock offset and RTT from PING/PONG (§11.1).

use std::collections::VecDeque;

use crate::consts::CLOCK_WINDOW;

/// Bounds PONG samples retained within `CLOCK_WINDOW` so a peer flooding PONGs cannot grow
/// `samples` unboundedly or make per-frame `offset()` linear scans expensive.
const MAX_SAMPLES: usize = 64;

#[derive(Debug, Default)]
pub(crate) struct ClockSync {
    /// (arrival, rtt, offset)
    samples: VecDeque<(i64, i64, i64)>,
    srtt: Option<f64>,
    rtt_var: Option<f64>,
}

impl ClockSync {
    /// t1 viewer send, t2 host receive, t3 host send, t4 viewer receive. Returns the RTT sample, or None when the
    /// times cannot be an echo of a PING sent within the clock window (the peer holds the key, not the truth).
    pub fn add(&mut self, t1: i64, t2: i64, t3: i64, t4: i64) -> Option<i64> {
        let flight = t4.checked_sub(t1)?;
        let hold = t3.checked_sub(t2)?;
        if !(0..=CLOCK_WINDOW).contains(&flight) || !(0..=flight).contains(&hold) {
            return None;
        }
        let rtt = flight - hold;
        let offset = (i128::from(t2) - i128::from(t1) + i128::from(t3) - i128::from(t4)) / 2;
        let offset = i64::try_from(offset).ok()?;
        self.samples.push_back((t4, rtt, offset));
        while self.samples.len() > 1
            && (self.samples.len() > MAX_SAMPLES
                || self
                    .samples
                    .front()
                    .is_some_and(|(at, _, _)| t4.saturating_sub(*at) > CLOCK_WINDOW))
        {
            self.samples.pop_front();
        }
        match self.srtt {
            Some(srtt) => {
                let diff = (rtt as f64 - srtt).abs();
                let var = self.rtt_var.unwrap_or(srtt / 2.0);
                self.rtt_var = Some(0.75 * var + 0.25 * diff);
                self.srtt = Some(srtt + (rtt as f64 - srtt) / 8.0);
            }
            None => {
                self.srtt = Some(rtt as f64);
                self.rtt_var = Some(rtt as f64 / 2.0);
            }
        }
        Some(rtt)
    }

    pub fn srtt_us(&self) -> Option<i64> {
        self.srtt.map(|srtt| srtt as i64)
    }

    pub fn rtt_var_us(&self) -> Option<i64> {
        self.rtt_var.map(|var| var as i64)
    }

    /// (offset host − viewer, error = RTT / 2) from the minimum-RTT sample of the last 2 s.
    pub fn offset(&self) -> Option<(i64, i64)> {
        self.samples
            .iter()
            .min_by_key(|(_, rtt, _)| *rtt)
            .map(|(_, rtt, offset)| (*offset, rtt / 2))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn offset_comes_from_the_minimum_rtt_sample() {
        let mut clock = ClockSync::default();
        assert_eq!(clock.offset(), None);
        // host clock = viewer + 1000; one-way 500 us each way.
        assert_eq!(clock.add(0, 1500, 1510, 1010), Some(1000));
        // a slower sample with asymmetric delay does not move the offset.
        clock.add(10_000, 16_000, 16_010, 12_010);
        assert_eq!(clock.offset(), Some((1000, 500)));
        assert_eq!(clock.srtt_us(), Some(1000 + (2000 - 1000) / 8));
        clock.add(3_000_000, 3_001_600, 3_001_610, 3_001_210);
        assert_eq!(
            clock.offset(),
            Some((1000, 600)),
            "older samples leave the 2 s window"
        );
    }

    /// A PONG whose times cannot echo a recent PING gives no sample and changes nothing.
    #[test]
    fn impossible_times_give_no_sample() {
        let mut clock = ClockSync::default();
        let now = 5_000_000;
        for (t1, t2, t3) in [
            (i64::MIN, 0, 0),
            (now + 1, 0, 0),
            (now - CLOCK_WINDOW - 1, 0, 0),
            (now - 1000, 10, 5),
            (now - 1000, 0, 2000),
            (now - 1000, i64::MIN, i64::MAX),
            (now - 1000, i64::MIN, i64::MIN),
        ] {
            assert_eq!(clock.add(t1, t2, t3, now), None, "{t1} {t2} {t3}");
        }
        assert_eq!((clock.offset(), clock.srtt_us()), (None, None));
    }

    #[test]
    fn pong_flood_within_clock_window_is_capped() {
        let mut clock = ClockSync::default();
        for i in 0..(MAX_SAMPLES * 4) as i64 {
            let t1 = i * 100;
            let t4 = t1 + 1000;
            assert_eq!(clock.add(t1, t1 + 500, t1 + 500, t4), Some(1000));
            assert!(clock.samples.len() <= MAX_SAMPLES);
        }
        assert_eq!(clock.samples.len(), MAX_SAMPLES);
    }
}
