//! Explicit, session-scoped conversion between endpoint clocks.

use snail_core::{ClockDomain, DurationNs, SessionId, TimestampNs};

use crate::sync::ClockSyncEstimate;

/// Immutable clock mapping tied to one session and estimator revision.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ClockMapper {
    session_id: SessionId,
    estimate: ClockSyncEstimate,
    max_age: DurationNs,
}

impl ClockMapper {
    /// Creates a session-scoped mapper from a published estimate.
    pub const fn new(
        session_id: SessionId,
        estimate: ClockSyncEstimate,
        max_age: DurationNs,
    ) -> Result<Self, ClockMappingError> {
        if session_id.get() == 0 {
            return Err(ClockMappingError::InvalidSession);
        }
        if estimate.revision == 0 || estimate.samples_used == 0 {
            return Err(ClockMappingError::InvalidEstimate);
        }
        Ok(Self {
            session_id,
            estimate,
            max_age,
        })
    }

    /// Session generation for which the mapping is valid.
    pub const fn session_id(self) -> SessionId {
        self.session_id
    }

    /// Estimator revision captured by this immutable mapper.
    pub const fn revision(self) -> u64 {
        self.estimate.revision
    }

    /// Conservative uncertainty to include once in deadline decisions.
    pub const fn uncertainty(self) -> DurationNs {
        self.estimate.uncertainty
    }

    /// Converts a PC timestamp to the headset clock.
    pub fn pc_to_headset(
        self,
        session_id: SessionId,
        timestamp: TimestampNs,
        now_local: TimestampNs,
    ) -> Result<TimestampNs, ClockMappingError> {
        self.validate_use(session_id, now_local)?;
        if timestamp.domain() != ClockDomain::Pc {
            return Err(ClockMappingError::WrongSourceDomain {
                expected: ClockDomain::Pc,
                actual: timestamp.domain(),
            });
        }
        map_signed(
            timestamp,
            ClockDomain::Headset,
            i128::from(self.estimate.offset_pc_to_headset.as_nanos()),
        )
    }

    /// Converts a headset timestamp to the PC clock.
    pub fn headset_to_pc(
        self,
        session_id: SessionId,
        timestamp: TimestampNs,
        now_local: TimestampNs,
    ) -> Result<TimestampNs, ClockMappingError> {
        self.validate_use(session_id, now_local)?;
        if timestamp.domain() != ClockDomain::Headset {
            return Err(ClockMappingError::WrongSourceDomain {
                expected: ClockDomain::Headset,
                actual: timestamp.domain(),
            });
        }
        map_signed(
            timestamp,
            ClockDomain::Pc,
            -i128::from(self.estimate.offset_pc_to_headset.as_nanos()),
        )
    }

    fn validate_use(
        self,
        session_id: SessionId,
        now_local: TimestampNs,
    ) -> Result<(), ClockMappingError> {
        if session_id != self.session_id {
            return Err(ClockMappingError::SessionMismatch);
        }
        if now_local.domain() != self.estimate.updated_at.domain() {
            return Err(ClockMappingError::WrongLocalClockDomain {
                expected: self.estimate.updated_at.domain(),
                actual: now_local.domain(),
            });
        }
        let age = now_local
            .checked_duration_since(self.estimate.updated_at)
            .map_err(|_| ClockMappingError::NonMonotonicUpdateTime)?;
        if age > self.max_age {
            return Err(ClockMappingError::Stale {
                age,
                maximum_age: self.max_age,
            });
        }
        Ok(())
    }
}

fn map_signed(
    timestamp: TimestampNs,
    target_domain: ClockDomain,
    signed_delta: i128,
) -> Result<TimestampNs, ClockMappingError> {
    let mapped = i128::from(timestamp.as_nanos())
        .checked_add(signed_delta)
        .ok_or(ClockMappingError::ArithmeticOverflow)?;
    let mapped = u64::try_from(mapped).map_err(|_| ClockMappingError::ArithmeticOverflow)?;
    Ok(TimestampNs::new(target_domain, mapped))
}

/// A clock mapping could not safely interpret the supplied timestamp.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ClockMappingError {
    /// Session zero cannot own a synchronized mapping.
    InvalidSession,
    /// Snapshot has no published estimator revision or contributing samples.
    InvalidEstimate,
    /// Caller attempted to reuse a mapping across session generations.
    SessionMismatch,
    /// Source timestamp belongs to the wrong endpoint clock.
    WrongSourceDomain {
        /// Required source domain.
        expected: ClockDomain,
        /// Supplied source domain.
        actual: ClockDomain,
    },
    /// Freshness was evaluated with a clock different from `updated_at`.
    WrongLocalClockDomain {
        /// Required local domain.
        expected: ClockDomain,
        /// Supplied local domain.
        actual: ClockDomain,
    },
    /// Freshness time predates the mapping update.
    NonMonotonicUpdateTime,
    /// Mapping age exceeds its caller-configured validity limit.
    Stale {
        /// Observed estimate age.
        age: DurationNs,
        /// Maximum accepted estimate age.
        maximum_age: DurationNs,
    },
    /// Signed mapping result falls outside `u64` timestamp range.
    ArithmeticOverflow,
}

impl core::fmt::Display for ClockMappingError {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::InvalidSession => formatter.write_str("clock mapping requires a nonzero session"),
            Self::InvalidEstimate => {
                formatter.write_str("clock mapping requires a published estimate")
            }
            Self::SessionMismatch => formatter.write_str("clock mapping session does not match"),
            Self::WrongSourceDomain { expected, actual } => {
                write!(
                    formatter,
                    "expected {expected:?} timestamp, received {actual:?}"
                )
            }
            Self::WrongLocalClockDomain { expected, actual } => write!(
                formatter,
                "mapping freshness requires {expected:?} clock, received {actual:?}"
            ),
            Self::NonMonotonicUpdateTime => {
                formatter.write_str("mapping freshness time predates its update")
            }
            Self::Stale { age, maximum_age } => write!(
                formatter,
                "mapping age {} ns exceeds {} ns",
                age.as_nanos(),
                maximum_age.as_nanos()
            ),
            Self::ArithmeticOverflow => formatter.write_str("mapped timestamp is out of range"),
        }
    }
}

impl std::error::Error for ClockMappingError {}

#[cfg(test)]
mod tests {
    use snail_core::{ClockDomain, DurationNs, SessionId, TimestampNs};

    use crate::sync::{ClockOffsetNs, ClockSyncEstimate};

    use super::{ClockMapper, ClockMappingError};

    const SESSION: SessionId = SessionId::new(7);

    fn estimate(offset: i64) -> ClockSyncEstimate {
        ClockSyncEstimate {
            offset_pc_to_headset: ClockOffsetNs::new(offset),
            best_rtt: DurationNs::new(4),
            uncertainty: DurationNs::new(2),
            updated_at: TimestampNs::new(ClockDomain::Pc, 1_000),
            revision: 3,
            samples_used: 3,
        }
    }

    #[test]
    fn positive_and_negative_offsets_round_trip() {
        for offset in [100, -100] {
            let mapper = ClockMapper::new(SESSION, estimate(offset), DurationNs::new(100))
                .expect("nonzero session is valid");
            let now = TimestampNs::new(ClockDomain::Pc, 1_050);
            let pc = TimestampNs::new(ClockDomain::Pc, 10_000);
            let headset = mapper
                .pc_to_headset(SESSION, pc, now)
                .expect("in-range timestamp must map");
            let round_trip = mapper
                .headset_to_pc(SESSION, headset, now)
                .expect("reverse mapping must succeed");

            assert_eq!(round_trip, pc);
        }
    }

    #[test]
    fn stale_and_cross_session_use_are_rejected() {
        let mapper = ClockMapper::new(SESSION, estimate(100), DurationNs::new(10))
            .expect("nonzero session is valid");
        let value = TimestampNs::new(ClockDomain::Headset, 2_000);

        assert_eq!(
            mapper.headset_to_pc(
                SessionId::new(8),
                value,
                TimestampNs::new(ClockDomain::Pc, 1_005),
            ),
            Err(ClockMappingError::SessionMismatch)
        );
        assert_eq!(
            mapper.headset_to_pc(SESSION, value, TimestampNs::new(ClockDomain::Pc, 1_011),),
            Err(ClockMappingError::Stale {
                age: DurationNs::new(11),
                maximum_age: DurationNs::new(10),
            })
        );
    }

    #[test]
    fn mapping_underflow_and_wrong_domains_are_visible() {
        let mapper = ClockMapper::new(SESSION, estimate(100), DurationNs::new(10))
            .expect("nonzero session is valid");
        let now = TimestampNs::new(ClockDomain::Pc, 1_005);
        assert_eq!(
            mapper.headset_to_pc(SESSION, TimestampNs::new(ClockDomain::Headset, 50), now,),
            Err(ClockMappingError::ArithmeticOverflow)
        );
        assert!(matches!(
            mapper.pc_to_headset(SESSION, TimestampNs::new(ClockDomain::Headset, 1_000), now,),
            Err(ClockMappingError::WrongSourceDomain { .. })
        ));
    }
}
