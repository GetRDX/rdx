//! Latency histograms for host pipeline stages, summarized the way the host's native
//! `stage_latency.h` summarizes them.

/// Mirrors `rdx_latency_summary`: percentiles are bucket upper edges, capped at the
/// exact maximum.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LatencySummary {
    pub count: u64,
    pub p50_us: i64,
    pub p90_us: i64,
    pub max_us: i64,
}

const BUCKETS: usize = 256;
/// The native histogram's bucket width, for stages measured in milliseconds.
pub const MILLISECOND_BUCKETS_US: i64 = 1000;
/// A finer width for stages that usually take well under a millisecond.
pub const FINE_BUCKETS_US: i64 = 100;

/// A fixed-size histogram; the last bucket collects everything beyond the range and
/// reports the maximum.
#[derive(Clone)]
pub struct LatencyHistogram {
    bucket_us: i64,
    buckets: [u64; BUCKETS],
    max_us: i64,
}

impl Default for LatencyHistogram {
    fn default() -> Self {
        Self::new(MILLISECOND_BUCKETS_US)
    }
}

impl LatencyHistogram {
    pub fn new(bucket_us: i64) -> Self {
        Self {
            bucket_us: bucket_us.max(1),
            buckets: [0; BUCKETS],
            max_us: 0,
        }
    }

    pub fn record(&mut self, latency_us: i64) {
        let latency_us = latency_us.max(0);
        let bucket = usize::try_from(latency_us / self.bucket_us)
            .unwrap_or(usize::MAX)
            .min(BUCKETS - 1);
        self.buckets[bucket] = self.buckets[bucket].saturating_add(1);
        self.max_us = self.max_us.max(latency_us);
    }

    fn percentile(&self, count: u64, percent: u64) -> i64 {
        let rank = (count.saturating_mul(percent)).div_ceil(100);
        let mut seen = 0u64;
        for (bucket, value) in self.buckets[..BUCKETS - 1].iter().enumerate() {
            seen += value;
            if seen >= rank {
                return ((bucket as i64 + 1) * self.bucket_us).min(self.max_us);
            }
        }
        self.max_us
    }

    pub fn summary(&self) -> LatencySummary {
        let count = self.buckets.iter().sum();
        if count == 0 {
            return LatencySummary::default();
        }
        LatencySummary {
            count,
            p50_us: self.percentile(count, 50),
            p90_us: self.percentile(count, 90),
            max_us: self.max_us,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn millisecond_buckets_match_the_native_summary() {
        assert_eq!(
            LatencyHistogram::default().summary(),
            LatencySummary::default()
        );
        let mut ages = LatencyHistogram::default();
        for ms in 1..=100 {
            ages.record(ms * 1000 + 400);
        }
        assert_eq!(
            ages.summary(),
            LatencySummary {
                count: 100,
                p50_us: 51_000,
                p90_us: 91_000,
                max_us: 100_400
            }
        );
        let mut tail = LatencyHistogram::default();
        for latency in [5000, 9_000_000, -30] {
            tail.record(latency);
        }
        assert_eq!(
            tail.summary(),
            LatencySummary {
                count: 3,
                p50_us: 6000,
                p90_us: 9_000_000,
                max_us: 9_000_000
            }
        );
    }

    #[test]
    fn fine_buckets_resolve_sub_millisecond_stages() {
        let mut submit = LatencyHistogram::new(FINE_BUCKETS_US);
        for us in [120, 180, 250, 260, 270, 310, 330, 350, 420, 2_000] {
            submit.record(us);
        }
        assert_eq!(
            submit.summary(),
            LatencySummary {
                count: 10,
                p50_us: 300,
                p90_us: 500,
                max_us: 2_000
            }
        );
        let mut beyond = LatencyHistogram::new(FINE_BUCKETS_US);
        beyond.record(60_000);
        assert_eq!(beyond.summary().p90_us, 60_000);
    }
}
