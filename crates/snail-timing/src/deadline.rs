//! Frame timing identity and basic deadline admission.

use snail_core::{ClockDomain, DurationNs, FrameId, SessionId, TimestampNs};

use crate::{ClockMapper, ClockMappingError};

/// Minimal immutable timing provenance for one frame.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FrameTiming {
    frame_id: FrameId,
    source_time: TimestampNs,
    render_pose_time: TimestampNs,
    target_display_time: TimestampNs,
}

impl FrameTiming {
    /// Creates a frame timing record with explicit endpoint domains.
    pub fn new(
        frame_id: FrameId,
        source_time: TimestampNs,
        render_pose_time: TimestampNs,
        target_display_time: TimestampNs,
    ) -> Result<Self, DeadlineError> {
        if source_time.domain() != ClockDomain::Pc {
            return Err(DeadlineError::WrongClockDomain("source_time"));
        }
        if render_pose_time.domain() != ClockDomain::Headset {
            return Err(DeadlineError::WrongClockDomain("render_pose_time"));
        }
        if target_display_time.domain() != ClockDomain::Headset {
            return Err(DeadlineError::WrongClockDomain("target_display_time"));
        }
        if target_display_time < render_pose_time {
            return Err(DeadlineError::NonMonotonicFrameTiming);
        }
        Ok(Self {
            frame_id,
            source_time,
            render_pose_time,
            target_display_time,
        })
    }

    /// Stable frame ID shared by all stages.
    pub const fn frame_id(self) -> FrameId {
        self.frame_id
    }

    /// PC-local time at which the source frame became available.
    pub const fn source_time(self) -> TimestampNs {
        self.source_time
    }

    /// Headset time represented by the actual render pose.
    pub const fn render_pose_time(self) -> TimestampNs {
        self.render_pose_time
    }

    /// Headset-authoritative presentation target.
    pub const fn target_display_time(self) -> TimestampNs {
        self.target_display_time
    }

    /// Maps the display target to the PC clock using a fresh session mapping.
    pub fn target_on_pc(
        self,
        mapper: ClockMapper,
        session_id: SessionId,
        now_local: TimestampNs,
    ) -> Result<TimestampNs, ClockMappingError> {
        mapper.headset_to_pc(session_id, self.target_display_time, now_local)
    }
}

/// Result of projecting all remaining work against one local deadline.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DeadlineStatus {
    /// Projected work fits before the deadline.
    OnTime {
        /// `now + remaining_work + uncertainty + safety_margin`.
        projected_completion: TimestampNs,
        /// Time left after projected completion.
        slack: DurationNs,
    },
    /// Projected work completes after the deadline.
    Late {
        /// `now + remaining_work + uncertainty + safety_margin`.
        projected_completion: TimestampNs,
        /// Amount by which projected completion exceeds the deadline.
        lateness: DurationNs,
    },
}

/// Checks a local deadline while charging each supplied duration exactly once.
pub fn check_deadline(
    now: TimestampNs,
    deadline: TimestampNs,
    remaining_work: DurationNs,
    uncertainty: DurationNs,
    safety_margin: DurationNs,
) -> Result<DeadlineStatus, DeadlineError> {
    if now.domain() != deadline.domain() {
        return Err(DeadlineError::WrongClockDomain("deadline"));
    }
    let projected_completion = now
        .checked_add(remaining_work)
        .and_then(|time| time.checked_add(uncertainty))
        .and_then(|time| time.checked_add(safety_margin))
        .ok_or(DeadlineError::ArithmeticOverflow)?;

    if projected_completion <= deadline {
        let slack = deadline
            .checked_duration_since(projected_completion)
            .map_err(|_| DeadlineError::ArithmeticOverflow)?;
        Ok(DeadlineStatus::OnTime {
            projected_completion,
            slack,
        })
    } else {
        let lateness = projected_completion
            .checked_duration_since(deadline)
            .map_err(|_| DeadlineError::ArithmeticOverflow)?;
        Ok(DeadlineStatus::Late {
            projected_completion,
            lateness,
        })
    }
}

/// Invalid frame timing or deadline arithmetic.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DeadlineError {
    /// A timestamp does not use the required endpoint/local clock.
    WrongClockDomain(&'static str),
    /// Display target precedes the render-pose validity time.
    NonMonotonicFrameTiming,
    /// Projected completion or duration arithmetic overflowed.
    ArithmeticOverflow,
}

impl core::fmt::Display for DeadlineError {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::WrongClockDomain(field) => write!(formatter, "wrong clock domain for {field}"),
            Self::NonMonotonicFrameTiming => {
                formatter.write_str("display target precedes render pose time")
            }
            Self::ArithmeticOverflow => formatter.write_str("deadline arithmetic overflow"),
        }
    }
}

impl std::error::Error for DeadlineError {}

#[cfg(test)]
mod tests {
    use snail_core::{ClockDomain, DurationNs, FrameId, TimestampNs};

    use super::{check_deadline, DeadlineError, DeadlineStatus, FrameTiming};

    #[test]
    fn deadline_reports_early_exact_and_late_completion() {
        let now = pc_time(100);
        let deadline = pc_time(120);

        assert_eq!(
            check_deadline(
                now,
                deadline,
                DurationNs::new(10),
                DurationNs::new(2),
                DurationNs::new(3),
            ),
            Ok(DeadlineStatus::OnTime {
                projected_completion: pc_time(115),
                slack: DurationNs::new(5),
            })
        );
        assert_eq!(
            check_deadline(
                now,
                deadline,
                DurationNs::new(10),
                DurationNs::new(5),
                DurationNs::new(5),
            ),
            Ok(DeadlineStatus::OnTime {
                projected_completion: deadline,
                slack: DurationNs::ZERO,
            })
        );
        assert_eq!(
            check_deadline(
                now,
                deadline,
                DurationNs::new(21),
                DurationNs::ZERO,
                DurationNs::ZERO,
            ),
            Ok(DeadlineStatus::Late {
                projected_completion: pc_time(121),
                lateness: DurationNs::new(1),
            })
        );
    }

    #[test]
    fn deadline_rejects_cross_clock_comparison_and_overflow() {
        assert_eq!(
            check_deadline(
                pc_time(100),
                TimestampNs::new(ClockDomain::Headset, 120),
                DurationNs::ZERO,
                DurationNs::ZERO,
                DurationNs::ZERO,
            ),
            Err(DeadlineError::WrongClockDomain("deadline"))
        );
        assert_eq!(
            check_deadline(
                pc_time(u64::MAX),
                pc_time(u64::MAX),
                DurationNs::new(1),
                DurationNs::ZERO,
                DurationNs::ZERO,
            ),
            Err(DeadlineError::ArithmeticOverflow)
        );
    }

    #[test]
    fn frame_timing_preserves_identity_and_pose_provenance() {
        let timing = FrameTiming::new(
            FrameId::new(8),
            pc_time(1_000),
            TimestampNs::new(ClockDomain::Headset, 2_000),
            TimestampNs::new(ClockDomain::Headset, 2_100),
        )
        .expect("domains and order are valid");

        assert_eq!(timing.frame_id(), FrameId::new(8));
        assert_eq!(timing.source_time(), pc_time(1_000));
    }

    fn pc_time(nanos: u64) -> TimestampNs {
        TimestampNs::new(ClockDomain::Pc, nanos)
    }
}
