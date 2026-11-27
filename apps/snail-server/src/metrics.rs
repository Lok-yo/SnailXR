//! Fixed-capacity diagnostic samples used only by the M6 PC receiver.

/// Maximum recent observations retained for one distribution.
pub(crate) const MAX_RETAINED_SAMPLES: usize = 512;

/// Exact summary of the bounded recent sample window.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct NsSummary {
    /// Observations seen over the complete session lifetime.
    pub total_observations: u64,
    /// Recent observations retained for percentile calculation.
    pub retained_observations: u16,
    /// Smallest retained value.
    pub minimum_ns: i64,
    /// Retained-window median.
    pub p50_ns: i64,
    /// Retained-window 95th percentile.
    pub p95_ns: i64,
    /// Retained-window 99th percentile.
    pub p99_ns: i64,
    /// Largest retained value.
    pub maximum_ns: i64,
}

#[derive(Clone, Debug)]
pub(crate) struct FixedNsSamples {
    values: [i64; MAX_RETAINED_SAMPLES],
    next: usize,
    retained: usize,
    total: u64,
}

impl Default for FixedNsSamples {
    fn default() -> Self {
        Self {
            values: [0; MAX_RETAINED_SAMPLES],
            next: 0,
            retained: 0,
            total: 0,
        }
    }
}

impl FixedNsSamples {
    pub(crate) fn observe(&mut self, value: i64) {
        self.values[self.next] = value;
        self.next = (self.next + 1) % MAX_RETAINED_SAMPLES;
        self.retained = (self.retained + 1).min(MAX_RETAINED_SAMPLES);
        self.total = self.total.saturating_add(1);
    }

    pub(crate) fn summary(&self) -> Option<NsSummary> {
        if self.retained == 0 {
            return None;
        }
        let mut sorted = [0_i64; MAX_RETAINED_SAMPLES];
        sorted[..self.retained].copy_from_slice(&self.values[..self.retained]);
        sorted[..self.retained].sort_unstable();
        let retained_observations =
            u16::try_from(self.retained).expect("fixed diagnostic capacity always fits in u16");
        Some(NsSummary {
            total_observations: self.total,
            retained_observations,
            minimum_ns: sorted[0],
            p50_ns: percentile(&sorted[..self.retained], 50),
            p95_ns: percentile(&sorted[..self.retained], 95),
            p99_ns: percentile(&sorted[..self.retained], 99),
            maximum_ns: sorted[self.retained - 1],
        })
    }
}

fn percentile(sorted: &[i64], percentile: usize) -> i64 {
    let index = (sorted.len() - 1).saturating_mul(percentile) / 100;
    sorted[index]
}

#[cfg(test)]
mod tests {
    use super::{FixedNsSamples, MAX_RETAINED_SAMPLES};

    #[test]
    fn diagnostic_history_is_fixed_and_reports_lifetime_count() {
        let mut samples = FixedNsSamples::default();
        for value in 0..(MAX_RETAINED_SAMPLES + 9) {
            samples.observe(i64::try_from(value).unwrap());
        }
        let summary = samples.summary().expect("observations produce a summary");
        assert_eq!(
            summary.total_observations,
            u64::try_from(MAX_RETAINED_SAMPLES + 9).unwrap()
        );
        assert_eq!(
            summary.retained_observations,
            u16::try_from(MAX_RETAINED_SAMPLES).unwrap()
        );
        assert_eq!(summary.minimum_ns, 9);
        assert_eq!(summary.maximum_ns, 520);
    }
}
