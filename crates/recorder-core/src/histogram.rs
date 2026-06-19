//! A fixed-bucket latency histogram for the **raw RTP ingress → first HTTP
//! socket write** path. Constant memory (one `u64` per bucket); percentiles are
//! reported as the upper bound of the containing bucket.

/// Upper bounds (inclusive) of each latency bucket, in microseconds. The final
/// implicit bucket catches everything above the last bound.
const BUCKETS_US: [u64; 16] = [
    1_000, 2_000, 5_000, 10_000, 20_000, 30_000, 40_000, 50_000, 60_000, 80_000, 100_000, 150_000,
    200_000, 300_000, 500_000, 1_000_000,
];

#[derive(Debug, Default, Clone)]
pub struct LatencyHistogram {
    counts: [u64; 17], // BUCKETS_US.len() + 1 overflow bucket
    total: u64,
    sum_us: u128,
    max_us: u64,
}

/// Percentile snapshot in milliseconds (rounded), plus count and max.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize)]
pub struct LatencySnapshot {
    pub count: u64,
    pub p50_ms: u64,
    pub p95_ms: u64,
    pub p99_ms: u64,
    pub max_ms: u64,
    pub mean_ms: u64,
}

impl LatencyHistogram {
    pub fn new() -> Self {
        Self::default()
    }

    /// Record one observation in microseconds.
    pub fn record_us(&mut self, us: u64) {
        let idx = match BUCKETS_US.iter().position(|&b| us <= b) {
            Some(i) => i,
            None => BUCKETS_US.len(),
        };
        self.counts[idx] += 1;
        self.total += 1;
        self.sum_us += us as u128;
        if us > self.max_us {
            self.max_us = us;
        }
    }

    pub fn count(&self) -> u64 {
        self.total
    }

    fn percentile_us(&self, q: f64) -> u64 {
        if self.total == 0 {
            return 0;
        }
        // Rank of the q-quantile (1-based, ceil).
        let target = ((self.total as f64) * q).ceil() as u64;
        let target = target.max(1);
        let mut cum = 0u64;
        for (i, &c) in self.counts.iter().enumerate() {
            cum += c;
            if cum >= target {
                return if i < BUCKETS_US.len() {
                    BUCKETS_US[i]
                } else {
                    // Overflow bucket: report the observed max.
                    self.max_us
                };
            }
        }
        self.max_us
    }

    pub fn snapshot(&self) -> LatencySnapshot {
        let mean_us = if self.total > 0 {
            (self.sum_us / self.total as u128) as u64
        } else {
            0
        };
        LatencySnapshot {
            count: self.total,
            p50_ms: us_to_ms(self.percentile_us(0.50)),
            p95_ms: us_to_ms(self.percentile_us(0.95)),
            p99_ms: us_to_ms(self.percentile_us(0.99)),
            max_ms: us_to_ms(self.max_us),
            mean_ms: us_to_ms(mean_us),
        }
    }
}

fn us_to_ms(us: u64) -> u64 {
    (us + 500) / 1000
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_is_zero() {
        let h = LatencyHistogram::new();
        assert_eq!(h.snapshot(), LatencySnapshot::default());
    }

    #[test]
    fn percentiles_track_distribution() {
        let mut h = LatencyHistogram::new();
        // 95 samples around 10 ms, 5 around 200 ms.
        for _ in 0..95 {
            h.record_us(9_500);
        }
        for _ in 0..5 {
            h.record_us(190_000);
        }
        let s = h.snapshot();
        assert_eq!(s.count, 100);
        assert_eq!(s.p50_ms, 10); // bucket upper bound 10_000us -> 10ms
        assert_eq!(s.p95_ms, 10);
        assert!(s.p99_ms >= 150, "p99 reflects the slow tail: {}", s.p99_ms);
        assert!(s.max_ms >= 190);
    }

    #[test]
    fn constant_memory_regardless_of_count() {
        let mut h = LatencyHistogram::new();
        for i in 0..1_000_000u64 {
            h.record_us(i % 50_000);
        }
        // Just assert it still produces a sane snapshot; size is compile-time fixed.
        assert_eq!(h.count(), 1_000_000);
        assert!(h.snapshot().p50_ms <= 50);
    }
}
