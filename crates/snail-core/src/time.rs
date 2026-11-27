//! Monotonic timestamp and duration values.

use core::cmp::Ordering;

/// Identifies the monotonic clock that produced a timestamp.
///
/// These are endpoint roles rather than operating-system or device names.
/// Native runtime clocks must be converted by future platform integrations.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
#[repr(u8)]
pub enum ClockDomain {
    /// Monotonic clock of the PC endpoint.
    Pc = 0,
    /// Monotonic clock of the headset endpoint.
    Headset = 1,
}

/// A point on a specific SnailXR monotonic clock, measured in nanoseconds.
///
/// A timestamp is not wall-clock time. Values in different clock domains are
/// intentionally unordered and require a future clock-mapping operation.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct TimestampNs {
    nanos: u64,
    domain: ClockDomain,
}

impl TimestampNs {
    /// Creates a timestamp in `domain`.
    pub const fn new(domain: ClockDomain, nanos: u64) -> Self {
        Self { nanos, domain }
    }

    /// Returns the raw monotonic-clock value in nanoseconds.
    pub const fn as_nanos(self) -> u64 {
        self.nanos
    }

    /// Returns the clock domain in which the value is meaningful.
    pub const fn domain(self) -> ClockDomain {
        self.domain
    }

    /// Adds a duration without changing clock domain.
    pub const fn checked_add(self, duration: DurationNs) -> Option<Self> {
        match self.nanos.checked_add(duration.as_nanos()) {
            Some(nanos) => Some(Self::new(self.domain, nanos)),
            None => None,
        }
    }

    /// Subtracts a duration without changing clock domain.
    pub const fn checked_sub(self, duration: DurationNs) -> Option<Self> {
        match self.nanos.checked_sub(duration.as_nanos()) {
            Some(nanos) => Some(Self::new(self.domain, nanos)),
            None => None,
        }
    }

    /// Calculates elapsed time from an earlier timestamp in the same domain.
    pub const fn checked_duration_since(
        self,
        earlier: Self,
    ) -> Result<DurationNs, TimeArithmeticError> {
        if !same_domain(self.domain, earlier.domain) {
            return Err(TimeArithmeticError::ClockDomainMismatch);
        }

        match self.nanos.checked_sub(earlier.nanos) {
            Some(nanos) => Ok(DurationNs::new(nanos)),
            None => Err(TimeArithmeticError::TimestampOrder),
        }
    }
}

impl PartialOrd for TimestampNs {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        (self.domain == other.domain).then(|| self.nanos.cmp(&other.nanos))
    }
}

const fn same_domain(left: ClockDomain, right: ClockDomain) -> bool {
    matches!(
        (left, right),
        (ClockDomain::Pc, ClockDomain::Pc) | (ClockDomain::Headset, ClockDomain::Headset)
    )
}

/// A non-negative span measured in nanoseconds.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
#[repr(transparent)]
pub struct DurationNs(u64);

impl DurationNs {
    /// A zero-length duration.
    pub const ZERO: Self = Self(0);

    /// Creates a duration from nanoseconds.
    pub const fn new(nanos: u64) -> Self {
        Self(nanos)
    }

    /// Returns the duration in nanoseconds.
    pub const fn as_nanos(self) -> u64 {
        self.0
    }

    /// Adds two durations, returning `None` on overflow.
    pub const fn checked_add(self, other: Self) -> Option<Self> {
        match self.0.checked_add(other.0) {
            Some(nanos) => Some(Self(nanos)),
            None => None,
        }
    }

    /// Subtracts a duration, returning `None` if it is greater than `self`.
    pub const fn checked_sub(self, other: Self) -> Option<Self> {
        match self.0.checked_sub(other.0) {
            Some(nanos) => Some(Self(nanos)),
            None => None,
        }
    }
}

impl From<u64> for DurationNs {
    fn from(value: u64) -> Self {
        Self::new(value)
    }
}

impl From<DurationNs> for u64 {
    fn from(value: DurationNs) -> Self {
        value.as_nanos()
    }
}

/// Explains why timestamp arithmetic could not be performed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TimeArithmeticError {
    /// The timestamps belong to different endpoint clocks.
    ClockDomainMismatch,
    /// The timestamp passed as `earlier` is later than the other timestamp.
    TimestampOrder,
}

impl core::fmt::Display for TimeArithmeticError {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::ClockDomainMismatch => formatter.write_str("clock domains do not match"),
            Self::TimestampOrder => {
                formatter.write_str("timestamps are not in chronological order")
            }
        }
    }
}

impl std::error::Error for TimeArithmeticError {}

#[cfg(test)]
mod tests {
    use core::cmp::Ordering;

    use super::{ClockDomain, DurationNs, TimeArithmeticError, TimestampNs};

    #[test]
    fn timestamps_from_different_clocks_are_not_ordered() {
        let pc = TimestampNs::new(ClockDomain::Pc, 100);
        let headset = TimestampNs::new(ClockDomain::Headset, 100);

        assert_eq!(pc.partial_cmp(&headset), None);
        assert_eq!(
            pc.checked_duration_since(headset),
            Err(TimeArithmeticError::ClockDomainMismatch)
        );
    }

    #[test]
    fn timestamp_arithmetic_preserves_domain_and_checks_order() {
        let start = TimestampNs::new(ClockDomain::Pc, 1_000);
        let end = start
            .checked_add(DurationNs::new(250))
            .expect("small addition must fit");

        assert_eq!(end.domain(), ClockDomain::Pc);
        assert_eq!(end.partial_cmp(&start), Some(Ordering::Greater));
        assert_eq!(end.checked_duration_since(start), Ok(DurationNs::new(250)));
        assert_eq!(
            start.checked_duration_since(end),
            Err(TimeArithmeticError::TimestampOrder)
        );
    }

    #[test]
    fn duration_and_timestamp_overflow_is_visible() {
        assert_eq!(
            DurationNs::new(u64::MAX).checked_add(DurationNs::new(1)),
            None
        );

        let latest = TimestampNs::new(ClockDomain::Headset, u64::MAX);
        assert_eq!(latest.checked_add(DurationNs::new(1)), None);
    }
}
