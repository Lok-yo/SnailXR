//! Four-timestamp clock synchronization and bounded estimation.

use snail_core::{ClockDomain, DurationNs, TimestampNs};

/// Maximum retained synchronization samples.
pub const MAX_SYNC_HISTORY: usize = 32;

/// Signed offset under SnailXR's single mapping convention:
///
/// `headset_time = pc_time + offset_pc_to_headset`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(transparent)]
pub struct ClockOffsetNs(i64);

impl ClockOffsetNs {
    /// Creates an offset measured in nanoseconds.
    pub const fn new(nanos: i64) -> Self {
        Self(nanos)
    }

    /// Returns the signed nanosecond value.
    pub const fn as_nanos(self) -> i64 {
        self.0
    }
}

/// Complete immutable timestamps from one synchronization exchange.
///
/// T1 and T4 are measured by the headset; T2 and T3 are measured by the PC.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ClockSyncSample {
    /// Headset request-send boundary.
    pub t1: TimestampNs,
    /// PC request-receive boundary.
    pub t2: TimestampNs,
    /// PC response-send boundary.
    pub t3: TimestampNs,
    /// Headset response-receive boundary.
    pub t4: TimestampNs,
}

impl ClockSyncSample {
    /// Validates domains and chronological order within each local clock.
    pub fn new(
        t1: TimestampNs,
        t2: TimestampNs,
        t3: TimestampNs,
        t4: TimestampNs,
    ) -> Result<Self, ClockSyncError> {
        ensure_domain(t1, ClockDomain::Headset, "t1")?;
        ensure_domain(t2, ClockDomain::Pc, "t2")?;
        ensure_domain(t3, ClockDomain::Pc, "t3")?;
        ensure_domain(t4, ClockDomain::Headset, "t4")?;
        if t3 < t2 {
            return Err(ClockSyncError::NonMonotonic("t2..t3"));
        }
        if t4 < t1 {
            return Err(ClockSyncError::NonMonotonic("t1..t4"));
        }
        Ok(Self { t1, t2, t3, t4 })
    }

    /// Computes RTT and signed PC-to-headset offset using `i128` intermediates.
    pub fn observe(self) -> Result<ClockSyncObservation, ClockSyncError> {
        let headset_round_trip = self.t4.as_nanos() - self.t1.as_nanos();
        let pc_processing = self.t3.as_nanos() - self.t2.as_nanos();
        let rtt = headset_round_trip
            .checked_sub(pc_processing)
            .ok_or(ClockSyncError::NegativeRtt)?;

        let first_leg = i128::from(self.t1.as_nanos()) - i128::from(self.t2.as_nanos());
        let second_leg = i128::from(self.t4.as_nanos()) - i128::from(self.t3.as_nanos());
        let offset = first_leg
            .checked_add(second_leg)
            .ok_or(ClockSyncError::ArithmeticOverflow)?
            / 2;
        let offset = i64::try_from(offset).map_err(|_| ClockSyncError::OffsetOutOfRange)?;

        Ok(ClockSyncObservation {
            offset_pc_to_headset: ClockOffsetNs::new(offset),
            rtt: DurationNs::new(rtt),
        })
    }
}

/// Pure estimate from one valid four-timestamp sample.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ClockSyncObservation {
    /// Signed offset under the documented PC-to-headset convention.
    pub offset_pc_to_headset: ClockOffsetNs,
    /// Network round trip with PC processing time removed.
    pub rtt: DurationNs,
}

/// Configuration for the bounded basic estimator.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ClockSyncConfig {
    history_capacity: usize,
    minimum_samples: usize,
    max_rtt_above_minimum: DurationNs,
}

impl ClockSyncConfig {
    /// Creates a configuration with no hidden, unbounded history.
    pub const fn new(
        history_capacity: usize,
        minimum_samples: usize,
        max_rtt_above_minimum: DurationNs,
    ) -> Result<Self, ClockSyncError> {
        if history_capacity == 0 || history_capacity > MAX_SYNC_HISTORY {
            return Err(ClockSyncError::InvalidConfiguration("history_capacity"));
        }
        if minimum_samples == 0 || minimum_samples > history_capacity {
            return Err(ClockSyncError::InvalidConfiguration("minimum_samples"));
        }
        Ok(Self {
            history_capacity,
            minimum_samples,
            max_rtt_above_minimum,
        })
    }

    /// Maximum number of retained accepted samples.
    pub const fn history_capacity(self) -> usize {
        self.history_capacity
    }

    /// Number of filtered samples required before publishing an estimate.
    pub const fn minimum_samples(self) -> usize {
        self.minimum_samples
    }

    /// RTT slack above the best retained RTT before rejecting an outlier.
    pub const fn max_rtt_above_minimum(self) -> DurationNs {
        self.max_rtt_above_minimum
    }
}

/// Immutable mapping snapshot published by the estimator.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ClockSyncEstimate {
    /// Median offset from accepted low-RTT samples.
    pub offset_pc_to_headset: ClockOffsetNs,
    /// Best RTT among the filtered samples.
    pub best_rtt: DurationNs,
    /// Conservative basic bound: half best RTT plus observed offset spread.
    pub uncertainty: DurationNs,
    /// Local time when the newest accepted sample was recorded.
    pub updated_at: TimestampNs,
    /// Monotonically increasing estimate generation.
    pub revision: u64,
    /// Number of samples used for this estimate.
    pub samples_used: u8,
}

/// Result of offering a structurally valid sample to the estimator.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ObserveOutcome {
    /// Sample entered the bounded history. An estimate may still require more samples.
    Accepted,
    /// Sample RTT exceeded the configurable limit above the best retained RTT.
    RejectedOutlier {
        /// RTT calculated for the rejected sample.
        rtt: DurationNs,
        /// Largest RTT that would have been admitted.
        maximum_accepted_rtt: DurationNs,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct StoredObservation {
    observation: ClockSyncObservation,
}

/// Bounded basic clock estimator with deterministic storage.
///
/// It deliberately does not estimate drift. Recalibration replaces old samples
/// through the fixed ring and publishes immutable snapshots.
#[derive(Clone, Debug)]
pub struct ClockSyncEstimator {
    local_domain: ClockDomain,
    config: ClockSyncConfig,
    samples: [Option<StoredObservation>; MAX_SYNC_HISTORY],
    next_index: usize,
    sample_count: usize,
    last_observed_at: Option<TimestampNs>,
    last_accepted_at: Option<TimestampNs>,
    revision: u64,
    accepted_samples: u64,
    rejected_outliers: u64,
}

impl ClockSyncEstimator {
    /// Creates an empty estimator whose update times use `local_domain`.
    pub const fn new(local_domain: ClockDomain, config: ClockSyncConfig) -> Self {
        Self {
            local_domain,
            config,
            samples: [None; MAX_SYNC_HISTORY],
            next_index: 0,
            sample_count: 0,
            last_observed_at: None,
            last_accepted_at: None,
            revision: 0,
            accepted_samples: 0,
            rejected_outliers: 0,
        }
    }

    /// Validates and offers a sample recorded at the consumer's local time.
    pub fn observe(
        &mut self,
        sample: ClockSyncSample,
        recorded_at: TimestampNs,
    ) -> Result<ObserveOutcome, ClockSyncError> {
        ensure_domain(recorded_at, self.local_domain, "recorded_at")?;
        let observation = sample.observe()?;
        if self
            .last_observed_at
            .is_some_and(|previous| recorded_at < previous)
        {
            return Err(ClockSyncError::NonMonotonic("recorded_at"));
        }
        self.last_observed_at = Some(recorded_at);

        if let Some(minimum_rtt) = self.minimum_rtt() {
            let maximum_accepted_rtt = minimum_rtt
                .checked_add(self.config.max_rtt_above_minimum)
                .unwrap_or(DurationNs::new(u64::MAX));
            if observation.rtt > maximum_accepted_rtt {
                self.rejected_outliers = self.rejected_outliers.saturating_add(1);
                return Ok(ObserveOutcome::RejectedOutlier {
                    rtt: observation.rtt,
                    maximum_accepted_rtt,
                });
            }
        }

        let next_revision = self
            .revision
            .checked_add(1)
            .ok_or(ClockSyncError::RevisionExhausted)?;
        self.samples[self.next_index] = Some(StoredObservation { observation });
        self.next_index = (self.next_index + 1) % self.config.history_capacity;
        self.sample_count = (self.sample_count + 1).min(self.config.history_capacity);
        self.last_accepted_at = Some(recorded_at);
        self.revision = next_revision;
        self.accepted_samples = self.accepted_samples.saturating_add(1);
        Ok(ObserveOutcome::Accepted)
    }

    /// Clears retained samples while advancing the mapping generation.
    ///
    /// This is the explicit recovery path after a persistently changed network
    /// baseline. A local clock discontinuity requires a new session and a new
    /// estimator. Lifetime counters are retained here.
    pub fn reset(&mut self) -> Result<(), ClockSyncError> {
        self.revision = self
            .revision
            .checked_add(1)
            .ok_or(ClockSyncError::RevisionExhausted)?;
        self.samples = [None; MAX_SYNC_HISTORY];
        self.next_index = 0;
        self.sample_count = 0;
        self.last_accepted_at = None;
        Ok(())
    }

    /// Returns a snapshot once enough low-RTT samples are available.
    pub fn estimate(&self) -> Option<ClockSyncEstimate> {
        let minimum_rtt = self.minimum_rtt()?;
        let cutoff = minimum_rtt
            .checked_add(self.config.max_rtt_above_minimum)
            .unwrap_or(DurationNs::new(u64::MAX));
        let mut offsets = [0_i64; MAX_SYNC_HISTORY];
        let mut used = 0_usize;

        for stored in self.samples.iter().flatten() {
            if stored.observation.rtt <= cutoff {
                offsets[used] = stored.observation.offset_pc_to_headset.as_nanos();
                used += 1;
            }
        }
        if used < self.config.minimum_samples {
            return None;
        }

        offsets[..used].sort_unstable();
        let median = if used.is_multiple_of(2) {
            let lower = i128::from(offsets[used / 2 - 1]);
            let upper = i128::from(offsets[used / 2]);
            i64::try_from((lower + upper) / 2).ok()?
        } else {
            offsets[used / 2]
        };
        let maximum_spread = offsets[..used]
            .iter()
            .map(|offset| i128::from(*offset).abs_diff(i128::from(median)))
            .max()
            .unwrap_or(0);
        let maximum_spread = u64::try_from(maximum_spread).ok()?;
        let half_rtt_rounded_up = minimum_rtt
            .as_nanos()
            .saturating_div(2)
            .saturating_add(minimum_rtt.as_nanos() % 2);
        let uncertainty = half_rtt_rounded_up.saturating_add(maximum_spread);

        Some(ClockSyncEstimate {
            offset_pc_to_headset: ClockOffsetNs::new(median),
            best_rtt: minimum_rtt,
            uncertainty: DurationNs::new(uncertainty),
            updated_at: self.last_accepted_at?,
            revision: self.revision,
            samples_used: u8::try_from(used).ok()?,
        })
    }

    /// Current retained item count; never exceeds configured capacity.
    pub const fn retained_samples(&self) -> usize {
        self.sample_count
    }

    /// Number of samples accepted over the estimator lifetime.
    pub const fn accepted_samples(&self) -> u64 {
        self.accepted_samples
    }

    /// Number of valid samples rejected solely for excessive RTT.
    pub const fn rejected_outliers(&self) -> u64 {
        self.rejected_outliers
    }

    fn minimum_rtt(&self) -> Option<DurationNs> {
        self.samples
            .iter()
            .flatten()
            .map(|stored| stored.observation.rtt)
            .min()
    }
}

/// Invalid synchronization input, configuration, or estimator state.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ClockSyncError {
    /// A timestamp came from the wrong endpoint clock.
    WrongClockDomain(&'static str),
    /// Local chronological order was violated.
    NonMonotonic(&'static str),
    /// PC processing time exceeded the complete measured exchange.
    NegativeRtt,
    /// Estimated signed offset cannot fit in `i64` nanoseconds.
    OffsetOutOfRange,
    /// Intermediate checked arithmetic failed.
    ArithmeticOverflow,
    /// Bounded estimator configuration is invalid.
    InvalidConfiguration(&'static str),
    /// Estimate revision would wrap.
    RevisionExhausted,
}

impl core::fmt::Display for ClockSyncError {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::WrongClockDomain(field) => write!(formatter, "wrong clock domain for {field}"),
            Self::NonMonotonic(field) => write!(formatter, "non-monotonic timestamps in {field}"),
            Self::NegativeRtt => formatter.write_str("clock-sync exchange has negative RTT"),
            Self::OffsetOutOfRange => formatter.write_str("clock offset exceeds i64 nanoseconds"),
            Self::ArithmeticOverflow => formatter.write_str("clock-sync arithmetic overflow"),
            Self::InvalidConfiguration(field) => {
                write!(formatter, "invalid clock-sync configuration: {field}")
            }
            Self::RevisionExhausted => formatter.write_str("clock mapping revision exhausted"),
        }
    }
}

impl std::error::Error for ClockSyncError {}

fn ensure_domain(
    timestamp: TimestampNs,
    expected: ClockDomain,
    field: &'static str,
) -> Result<(), ClockSyncError> {
    if timestamp.domain() != expected {
        return Err(ClockSyncError::WrongClockDomain(field));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use snail_core::{ClockDomain, DurationNs, TimestampNs};

    use super::{
        ClockSyncConfig, ClockSyncError, ClockSyncEstimator, ClockSyncSample, ObserveOutcome,
        MAX_SYNC_HISTORY,
    };

    fn sample(t1: u64, t2: u64, t3: u64, t4: u64) -> ClockSyncSample {
        ClockSyncSample::new(
            TimestampNs::new(ClockDomain::Headset, t1),
            TimestampNs::new(ClockDomain::Pc, t2),
            TimestampNs::new(ClockDomain::Pc, t3),
            TimestampNs::new(ClockDomain::Headset, t4),
        )
        .expect("test timestamps have correct domains and order")
    }

    #[test]
    fn offset_sign_matches_pc_to_headset_convention() {
        let ahead = sample(1_000, 902, 903, 1_005)
            .observe()
            .expect("valid exchange must estimate");
        let behind = sample(1_000, 1_102, 1_103, 1_005)
            .observe()
            .expect("valid exchange must estimate");

        assert_eq!(ahead.rtt, DurationNs::new(4));
        assert_eq!(ahead.offset_pc_to_headset.as_nanos(), 100);
        assert_eq!(behind.offset_pc_to_headset.as_nanos(), -100);
    }

    #[test]
    fn server_processing_is_removed_from_rtt() {
        let observation = sample(1_000, 902, 912, 1_014)
            .observe()
            .expect("valid exchange must estimate");
        assert_eq!(observation.rtt, DurationNs::new(4));
        assert_eq!(observation.offset_pc_to_headset.as_nanos(), 100);
    }

    #[test]
    fn wrong_domains_and_impossible_rtt_are_rejected() {
        assert_eq!(
            ClockSyncSample::new(
                TimestampNs::new(ClockDomain::Pc, 1),
                TimestampNs::new(ClockDomain::Pc, 2),
                TimestampNs::new(ClockDomain::Pc, 3),
                TimestampNs::new(ClockDomain::Headset, 4),
            ),
            Err(ClockSyncError::WrongClockDomain("t1"))
        );
        assert_eq!(
            sample(100, 200, 220, 110).observe(),
            Err(ClockSyncError::NegativeRtt)
        );
    }

    #[test]
    fn estimate_waits_for_minimum_and_rejects_high_rtt_outlier() {
        let config = ClockSyncConfig::new(8, 2, DurationNs::new(10))
            .expect("bounded test configuration is valid");
        let mut estimator = ClockSyncEstimator::new(ClockDomain::Pc, config);
        assert_eq!(
            estimator
                .observe(sample(1_000, 902, 903, 1_005), pc_time(1))
                .expect("first sample is structurally valid"),
            ObserveOutcome::Accepted
        );
        assert_eq!(estimator.estimate(), None);
        estimator
            .observe(sample(2_000, 1_901, 1_902, 2_004), pc_time(2))
            .expect("second sample is valid");
        let estimate = estimator.estimate().expect("minimum sample count reached");
        assert_eq!(estimate.offset_pc_to_headset.as_nanos(), 100);
        assert_eq!(estimate.best_rtt, DurationNs::new(3));

        assert!(matches!(
            estimator
                .observe(sample(3_000, 2_950, 2_951, 3_101), pc_time(3))
                .expect("outlier has valid structure"),
            ObserveOutcome::RejectedOutlier { .. }
        ));
        assert_eq!(estimator.rejected_outliers(), 1);
    }

    #[test]
    fn retained_history_never_exceeds_configured_capacity() {
        let config = ClockSyncConfig::new(3, 1, DurationNs::new(u64::MAX))
            .expect("bounded test configuration is valid");
        let mut estimator = ClockSyncEstimator::new(ClockDomain::Headset, config);
        for index in 0..100_u64 {
            estimator
                .observe(
                    sample(1_000 + index, 902 + index, 903 + index, 1_005 + index),
                    TimestampNs::new(ClockDomain::Headset, index),
                )
                .expect("ordered samples must be accepted");
        }
        assert_eq!(estimator.retained_samples(), 3);
        assert_eq!(estimator.accepted_samples(), 100);
    }

    #[test]
    fn configuration_and_recording_domain_are_checked() {
        assert!(matches!(
            ClockSyncConfig::new(MAX_SYNC_HISTORY + 1, 1, DurationNs::ZERO),
            Err(ClockSyncError::InvalidConfiguration("history_capacity"))
        ));
        let config = ClockSyncConfig::new(2, 1, DurationNs::ZERO)
            .expect("bounded test configuration is valid");
        let mut estimator = ClockSyncEstimator::new(ClockDomain::Pc, config);
        assert_eq!(
            estimator.observe(
                sample(1_000, 902, 903, 1_005),
                TimestampNs::new(ClockDomain::Headset, 1),
            ),
            Err(ClockSyncError::WrongClockDomain("recorded_at"))
        );
    }

    #[test]
    fn asymmetric_delay_is_reflected_in_uncertainty() {
        let observation = sample(1_000, 901, 902, 1_007)
            .observe()
            .expect("asymmetric exchange remains structurally valid");
        assert_eq!(observation.offset_pc_to_headset.as_nanos(), 102);
        assert_eq!(observation.rtt, DurationNs::new(6));

        let config = ClockSyncConfig::new(1, 1, DurationNs::ZERO)
            .expect("single-sample experiment is valid");
        let mut estimator = ClockSyncEstimator::new(ClockDomain::Pc, config);
        estimator
            .observe(sample(1_000, 901, 902, 1_007), pc_time(1))
            .expect("sample must be accepted");
        assert_eq!(
            estimator
                .estimate()
                .expect("one sample is enough for this test")
                .uncertainty,
            DurationNs::new(3)
        );
    }

    #[test]
    fn reset_removes_mapping_without_reusing_revision() {
        let config =
            ClockSyncConfig::new(1, 1, DurationNs::ZERO).expect("single-sample estimator is valid");
        let mut estimator = ClockSyncEstimator::new(ClockDomain::Pc, config);
        estimator
            .observe(sample(1_000, 902, 903, 1_005), pc_time(1))
            .expect("sample must be accepted");
        let old_revision = estimator
            .estimate()
            .expect("one sample publishes an estimate")
            .revision;

        estimator.reset().expect("small revision can advance");
        assert_eq!(estimator.estimate(), None);
        estimator
            .observe(sample(2_000, 1_902, 1_903, 2_005), pc_time(2))
            .expect("post-reset sample must be accepted");
        assert!(
            estimator
                .estimate()
                .expect("new sample publishes an estimate")
                .revision
                > old_revision
        );
    }

    fn pc_time(nanos: u64) -> TimestampNs {
        TimestampNs::new(ClockDomain::Pc, nanos)
    }
}
