//! Allocation-free logarithmic timing buckets; aggregate output is teardown-only.

use std::sync::atomic::{AtomicU64, Ordering};

pub(crate) struct TimingHistogram {
    buckets: [AtomicU64; 64],
    maximum: AtomicU64,
}

impl Default for TimingHistogram {
    fn default() -> Self {
        Self {
            buckets: std::array::from_fn(|_| AtomicU64::new(0)),
            maximum: AtomicU64::new(0),
        }
    }
}

impl TimingHistogram {
    pub fn record(&self, ns: u64) {
        let index = if ns == 0 {
            0
        } else {
            (64 - ns.leading_zeros()) as usize - 1
        };
        self.buckets[index].fetch_add(1, Ordering::Relaxed);
        self.maximum.fetch_max(ns, Ordering::Relaxed);
    }

    pub fn report(&self) -> TimingReport {
        let counts = self
            .buckets
            .each_ref()
            .map(|bucket| bucket.load(Ordering::Relaxed));
        let samples = counts.iter().copied().fold(0_u64, u64::saturating_add);
        let upper = |percent: u64| {
            if samples == 0 {
                return None;
            }
            let rank = samples.saturating_mul(percent).div_ceil(100);
            let mut count = 0_u64;
            for (index, value) in counts.iter().enumerate() {
                count = count.saturating_add(*value);
                if count >= rank {
                    return Some(if index == 63 {
                        u64::MAX
                    } else {
                        (1_u64 << (index + 1)) - 1
                    });
                }
            }
            None
        };
        TimingReport {
            samples,
            p50_upper_ns: upper(50),
            p95_upper_ns: upper(95),
            p99_upper_ns: upper(99),
            maximum_ns: self.maximum.load(Ordering::Relaxed),
        }
    }
}

#[derive(Debug)]
pub(crate) struct TimingReport {
    pub samples: u64,
    pub p50_upper_ns: Option<u64>,
    pub p95_upper_ns: Option<u64>,
    pub p99_upper_ns: Option<u64>,
    pub maximum_ns: u64,
}

impl std::fmt::Display for TimingReport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "samples={} p50_upper_ns={:?} p95_upper_ns={:?} p99_upper_ns={:?} max_ns={}",
            self.samples, self.p50_upper_ns, self.p95_upper_ns, self.p99_upper_ns, self.maximum_ns
        )
    }
}
