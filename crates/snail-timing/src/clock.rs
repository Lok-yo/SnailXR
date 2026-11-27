//! A monotonic, endpoint-domain clock wrapper.

use std::time::Instant;

use snail_core::{ClockDomain, TimestampNs};

/// A process-local monotonic clock anchored at construction.
///
/// Its zero point has meaning only inside the current SnailXR session epoch.
/// Recreating this clock after a process/runtime restart requires invalidating
/// prior mappings and starting a new session generation.
#[derive(Clone, Debug)]
pub struct MonotonicClock {
    domain: ClockDomain,
    origin: Instant,
}

impl MonotonicClock {
    /// Creates a new zero-based monotonic clock for an endpoint role.
    pub fn new(domain: ClockDomain) -> Self {
        Self {
            domain,
            origin: Instant::now(),
        }
    }

    /// Returns the clock domain attached to produced timestamps.
    pub const fn domain(&self) -> ClockDomain {
        self.domain
    }

    /// Reads elapsed nanoseconds since construction.
    pub fn now(&self) -> Result<TimestampNs, MonotonicClockError> {
        let nanos = self.origin.elapsed().as_nanos();
        let nanos = u64::try_from(nanos).map_err(|_| MonotonicClockError::OutOfRange)?;
        Ok(TimestampNs::new(self.domain, nanos))
    }
}

/// Failure to represent an `Instant` duration as a SnailXR timestamp.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MonotonicClockError {
    /// Elapsed nanoseconds exceeded the `u64` wire range.
    OutOfRange,
}

impl core::fmt::Display for MonotonicClockError {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        formatter.write_str("monotonic clock value exceeds the SnailXR timestamp range")
    }
}

impl std::error::Error for MonotonicClockError {}

#[cfg(test)]
mod tests {
    use snail_core::ClockDomain;

    use super::MonotonicClock;

    #[test]
    fn reads_are_non_decreasing_and_keep_the_domain() {
        let clock = MonotonicClock::new(ClockDomain::Pc);
        let first = clock.now().expect("fresh clock fits in u64 nanoseconds");
        let second = clock.now().expect("fresh clock fits in u64 nanoseconds");

        assert_eq!(first.domain(), ClockDomain::Pc);
        assert!(second >= first);
    }
}
