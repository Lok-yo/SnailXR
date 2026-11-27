use std::sync::atomic::{AtomicU64, AtomicU8, Ordering};
use std::sync::{Mutex, TryLockError};

use crate::{InvalidationReason, PoseUpdate};

// Keep one inline fixed-size sample; boxing would add an allocation to every
// publish/read and undermine the single-slot bounded contract.
#[allow(clippy::large_enum_variant)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
enum Value {
    #[default]
    Empty,
    Sample(PoseUpdate),
    Invalidated(InvalidationReason),
}

#[derive(Debug, Default)]
struct StoredValue {
    serial: u64,
    value: Value,
}

/// Snapshot of the only value retained by the local publisher.
// This public copyable snapshot intentionally keeps the sample inline; it is
// a single fixed-size value, not a growable collection.
#[allow(clippy::large_enum_variant)]
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum SlotSnapshot {
    Empty,
    Sample(PoseUpdate),
    Invalidated(InvalidationReason),
}

/// Result of replacing the current slot value.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PublishResult {
    /// The slot had no prior sample.
    Published,
    /// The prior value was replaced; no history was retained.
    Replaced,
}

/// Why a newest-only slot operation could not proceed immediately.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SlotError {
    Busy,
    Poisoned,
    InvalidSample,
}

impl core::fmt::Display for SlotError {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Busy => formatter.write_str("latest pose slot is busy"),
            Self::Poisoned => formatter.write_str("latest pose slot is poisoned"),
            Self::InvalidSample => formatter.write_str("pose update is malformed"),
        }
    }
}

impl std::error::Error for SlotError {}

/// Fixed-capacity newest-pose slot. Every operation is try-lock only.
#[derive(Debug, Default)]
pub struct LatestPoseSlot {
    value: Mutex<StoredValue>,
    invalidation_serial: AtomicU64,
    invalidation_reason: AtomicU8,
    published: AtomicU64,
    replaced: AtomicU64,
    invalidations: AtomicU64,
    busy_writes: AtomicU64,
    busy_reads: AtomicU64,
}

impl LatestPoseSlot {
    /// Replaces the slot with a validated pose, never waiting for another user.
    pub fn try_publish(&self, update: PoseUpdate) -> Result<PublishResult, SlotError> {
        if !update.is_well_formed() {
            return Err(SlotError::InvalidSample);
        }
        let mut value = self.try_lock_write()?;
        let serial = self.invalidation_serial.load(Ordering::Acquire);
        if serial == u64::MAX {
            return Err(SlotError::Poisoned);
        }
        let result = if value.serial == serial && matches!(value.value, Value::Sample(_)) {
            self.replaced.fetch_add(1, Ordering::Relaxed);
            PublishResult::Replaced
        } else {
            PublishResult::Published
        };
        *value = StoredValue {
            serial,
            value: Value::Sample(update),
        };
        self.published.fetch_add(1, Ordering::Relaxed);
        Ok(result)
    }

    /// Invalidates the current sample without retaining prior poses.
    pub fn try_invalidate(&self, reason: InvalidationReason) -> Result<(), SlotError> {
        let mut value = self.try_lock_write()?;
        *value = StoredValue {
            serial: self.invalidation_serial.load(Ordering::Acquire),
            value: Value::Invalidated(reason),
        };
        self.invalidations.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    /// Clears any sample or invalidation state.
    pub fn try_clear(&self) -> Result<(), SlotError> {
        let mut value = self.try_lock_write()?;
        *value = StoredValue {
            serial: self.invalidation_serial.load(Ordering::Acquire),
            value: Value::Empty,
        };
        Ok(())
    }

    /// Makes any previously published value unusable immediately, even while a
    /// reader holds the mutex. No wait/retry is needed by session teardown.
    pub fn invalidate(&self, reason: InvalidationReason) {
        self.invalidation_reason
            .store(reason as u8, Ordering::Release);
        let _ =
            self.invalidation_serial
                .fetch_update(Ordering::AcqRel, Ordering::Acquire, |serial| {
                    serial.checked_add(1)
                });
        self.invalidations.fetch_add(1, Ordering::Relaxed);
    }

    /// Copies the current slot state without waiting.
    pub fn try_snapshot(&self) -> Result<SlotSnapshot, SlotError> {
        let before = self.invalidation_serial.load(Ordering::Acquire);
        match self.value.try_lock() {
            Ok(value) => {
                let after = self.invalidation_serial.load(Ordering::Acquire);
                if before != after || value.serial != after || after == u64::MAX {
                    return Ok(SlotSnapshot::Invalidated(
                        InvalidationReason::from_wire(
                            self.invalidation_reason.load(Ordering::Acquire),
                        )
                        .unwrap_or(InvalidationReason::ServerStopping),
                    ));
                }
                Ok(match value.value {
                    Value::Empty => SlotSnapshot::Empty,
                    Value::Sample(sample) => SlotSnapshot::Sample(sample),
                    Value::Invalidated(reason) => SlotSnapshot::Invalidated(reason),
                })
            }
            Err(TryLockError::WouldBlock) => {
                self.busy_reads.fetch_add(1, Ordering::Relaxed);
                Err(SlotError::Busy)
            }
            Err(TryLockError::Poisoned(_)) => Err(SlotError::Poisoned),
        }
    }

    /// Returns bounded lifetime diagnostics for this slot.
    pub fn stats(&self) -> SlotStats {
        SlotStats {
            published: self.published.load(Ordering::Relaxed),
            replaced: self.replaced.load(Ordering::Relaxed),
            invalidations: self.invalidations.load(Ordering::Relaxed),
            busy_writes: self.busy_writes.load(Ordering::Relaxed),
            busy_reads: self.busy_reads.load(Ordering::Relaxed),
        }
    }

    fn try_lock_write(&self) -> Result<std::sync::MutexGuard<'_, StoredValue>, SlotError> {
        match self.value.try_lock() {
            Ok(value) => Ok(value),
            Err(TryLockError::WouldBlock) => {
                self.busy_writes.fetch_add(1, Ordering::Relaxed);
                Err(SlotError::Busy)
            }
            Err(TryLockError::Poisoned(_)) => Err(SlotError::Poisoned),
        }
    }
}

/// Fixed counters for newest-slot admission and contention.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct SlotStats {
    pub published: u64,
    pub replaced: u64,
    pub invalidations: u64,
    pub busy_writes: u64,
    pub busy_reads: u64,
}

#[cfg(test)]
mod tests {
    use snail_core::{
        ClockDomain, DurationNs, Pose, PoseComponentState, PoseSample, PoseValidity,
        ReferenceSpaceGeneration, SessionId, TimestampNs,
    };

    use crate::{InvalidationReason, PoseSource, PoseUpdate};

    use super::{LatestPoseSlot, PublishResult, SlotError, SlotSnapshot};

    fn update(sequence: u32) -> PoseUpdate {
        let pc = TimestampNs::new(ClockDomain::Pc, u64::from(sequence) + 100);
        let headset = TimestampNs::new(ClockDomain::Headset, u64::from(sequence) + 50);
        PoseUpdate {
            source: PoseSource::SyntheticAppSpace,
            source_space_id: 1,
            session_id: SessionId::new(2),
            sequence,
            reference_space_generation: ReferenceSpaceGeneration::INITIAL,
            clock_mapping_revision: 1,
            spatial_transform_revision: 1,
            observed_at_headset: headset,
            pose_time_headset: headset,
            target_display_time_headset: headset,
            received_at_pc: pc,
            observed_at_pc: pc,
            pose_time_pc: pc,
            target_display_time_pc: pc,
            mapping_uncertainty: DurationNs::ZERO,
            head: PoseSample {
                pose: Pose::IDENTITY,
                validity: PoseValidity {
                    position: PoseComponentState::Tracked,
                    orientation: PoseComponentState::Tracked,
                    linear_velocity_valid: false,
                    angular_velocity_valid: false,
                },
                predicted: false,
            },
        }
    }

    #[test]
    fn publishing_overwrites_the_prior_sample_and_invalidation_clears_it() {
        let slot = LatestPoseSlot::default();
        assert_eq!(slot.try_publish(update(1)), Ok(PublishResult::Published));
        assert_eq!(slot.try_publish(update(2)), Ok(PublishResult::Replaced));
        assert_eq!(slot.try_snapshot(), Ok(SlotSnapshot::Sample(update(2))));

        slot.try_invalidate(InvalidationReason::ReferenceSpaceChanged)
            .unwrap();
        assert_eq!(
            slot.try_snapshot(),
            Ok(SlotSnapshot::Invalidated(
                InvalidationReason::ReferenceSpaceChanged
            ))
        );
        assert_eq!(slot.stats().replaced, 1);
    }

    #[test]
    fn contention_returns_immediately_and_is_counted() {
        let slot = LatestPoseSlot::default();
        let _guard = slot.value.lock().unwrap();

        assert_eq!(slot.try_snapshot(), Err(SlotError::Busy));
        assert_eq!(slot.try_publish(update(1)), Err(SlotError::Busy));
        assert_eq!(slot.stats().busy_reads, 1);
        assert_eq!(slot.stats().busy_writes, 1);
    }

    #[test]
    fn teardown_invalidation_cannot_leave_a_retained_pose_when_contended() {
        let slot = LatestPoseSlot::default();
        slot.try_publish(update(1)).unwrap();
        let guard = slot.value.lock().unwrap();
        slot.invalidate(InvalidationReason::SessionEnded);
        drop(guard);
        assert_eq!(
            slot.try_snapshot(),
            Ok(SlotSnapshot::Invalidated(InvalidationReason::SessionEnded))
        );
        slot.try_publish(update(2)).unwrap();
        assert_eq!(slot.try_snapshot(), Ok(SlotSnapshot::Sample(update(2))));
    }
}
