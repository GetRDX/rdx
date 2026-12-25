//! Small bounded statistics helpers.

use std::collections::VecDeque;

/// Keeps the newest `capacity` samples for percentile summaries.
#[derive(Debug, Clone)]
pub(crate) struct Reservoir {
    samples: VecDeque<u32>,
    capacity: usize,
    count: u64,
    max: u32,
}

impl Reservoir {
    pub fn new(capacity: usize) -> Self {
        Self {
            samples: VecDeque::with_capacity(capacity),
            capacity,
            count: 0,
            max: 0,
        }
    }

    pub fn record(&mut self, value: i64) {
        let value = value.clamp(0, u32::MAX as i64) as u32;
        if self.samples.len() == self.capacity {
            self.samples.pop_front();
        }
        self.samples.push_back(value);
        self.count += 1;
        self.max = self.max.max(value);
    }

    /// (count, p50, p90, max)
    pub fn summary(&self) -> (u64, u32, u32, u32) {
        let mut sorted: Vec<u32> = self.samples.iter().copied().collect();
        sorted.sort_unstable();
        (
            self.count,
            percentile_u32(&sorted, 0.5),
            percentile_u32(&sorted, 0.9),
            self.max,
        )
    }
}

fn percentile_u32(sorted: &[u32], quantile: f64) -> u32 {
    if sorted.is_empty() {
        return 0;
    }
    let index = ((sorted.len() - 1) as f64 * quantile).round() as usize;
    sorted[index]
}

/// Nearest-rank percentile of unsorted values (sorts a copy).
pub(crate) fn percentile(values: &mut [i64], quantile: f64) -> Option<i64> {
    if values.is_empty() {
        return None;
    }
    let index = ((values.len() - 1) as f64 * quantile).round() as usize;
    let (_, value, _) = values.select_nth_unstable(index);
    Some(*value)
}

/// Median consecutive spacing of `timestamps`, clamped to `[min, max]`, or `default` when fewer
/// than two timestamps exist. Using the median resists both idle gaps and link-stall bunching.
pub(crate) fn cadence_interval_us(
    timestamps: &VecDeque<i64>,
    default: i64,
    min: i64,
    max: i64,
) -> i64 {
    let len = timestamps.len();
    if len < 2 {
        return default;
    }
    let mut deltas = [0i64; 16];
    let pairs = (len - 1).min(deltas.len());
    let start = len - 1 - pairs;
    let mut count = 0;
    for i in 0..pairs {
        let dt = timestamps[start + i + 1].saturating_sub(timestamps[start + i]);
        if dt >= 0 {
            deltas[count] = dt;
            count += 1;
        }
    }
    percentile(&mut deltas[..count], 0.5)
        .unwrap_or(default)
        .clamp(min, max)
}

/// Timestamps within a sliding span, capped in count.
#[derive(Debug, Clone, Default)]
pub(crate) struct RateWindow {
    times: VecDeque<i64>,
}

impl RateWindow {
    pub fn count(&mut self, now: i64, span: i64) -> usize {
        while self.times.front().is_some_and(|at| now - at >= span) {
            self.times.pop_front();
        }
        self.times.len()
    }

    pub fn push(&mut self, now: i64) {
        self.times.push_back(now);
    }

    /// The time at which the count within `span` next drops (the oldest entry expires).
    pub fn next_expiry(&self, span: i64) -> Option<i64> {
        self.times.front().map(|at| at + span)
    }
}

/// Bytes per millisecond over the last second, in a fixed ring (bounded memory, §6.4 reply budget).
/// Maintains an O(1) running sum rather than scanning all 1000 slots on each `total()` call.
#[derive(Debug, Clone)]
pub(crate) struct SecondCounter {
    buckets: [u64; 1000],
    sum: u64,
    last_ms: Option<i64>,
}

impl Default for SecondCounter {
    fn default() -> Self {
        Self {
            buckets: [0; 1000],
            sum: 0,
            last_ms: None,
        }
    }
}

impl SecondCounter {
    fn advance(&mut self, ms: i64) {
        let Some(last) = self.last_ms else {
            self.last_ms = Some(ms);
            return;
        };
        if ms <= last {
            return;
        }
        let delta = ms.saturating_sub(last);
        if delta >= 1000 {
            self.buckets.fill(0);
            self.sum = 0;
        } else {
            for step in (last + 1)..=ms {
                let slot = step.rem_euclid(1000) as usize;
                self.sum -= self.buckets[slot];
                self.buckets[slot] = 0;
            }
        }
        self.last_ms = Some(ms);
    }

    pub fn add(&mut self, now: i64, bytes: u64) {
        let ms = now.div_euclid(1000);
        self.advance(ms);
        if let Some(last) = self.last_ms {
            if ms <= last.saturating_sub(1000) {
                return;
            }
        }
        let slot = ms.rem_euclid(1000) as usize;
        self.buckets[slot] += bytes;
        self.sum += bytes;
    }

    /// Total over the last second, the current millisecond included.
    pub fn total(&mut self, now: i64) -> u64 {
        let ms = now.div_euclid(1000);
        self.advance(ms);
        self.sum
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reservoir_and_percentiles() {
        let mut reservoir = Reservoir::new(4);
        for value in [5, 1, 9, 3, 7] {
            reservoir.record(value);
        }
        assert_eq!(reservoir.summary(), (5, 7, 9, 9));
        assert_eq!(percentile(&mut [3, 1, 2], 0.5), Some(2));
        assert_eq!(percentile(&mut [], 0.5), None);
    }

    #[test]
    fn second_counter_slides() {
        let mut counter = SecondCounter::default();
        counter.add(0, 100);
        counter.add(500_000, 50);
        assert_eq!(counter.total(500_000), 150);
        assert_eq!(counter.total(1_000_000), 50);
        assert_eq!(counter.total(1_500_000), 0);
        let mut window = RateWindow::default();
        window.push(0);
        window.push(10);
        assert_eq!(window.count(10, 1_000_000), 2);
        assert_eq!(window.count(1_000_000, 1_000_000), 1);
    }
}
