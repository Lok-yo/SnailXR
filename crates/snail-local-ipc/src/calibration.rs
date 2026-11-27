//! Separate explicit-calibration profile; pose IPC v1 stays unchanged.

mod socket;
#[cfg(test)]
mod tests;
mod wire;

use crate::ServerEpoch;
use snail_core::TimestampNs;
use snail_runtime::{
    head_reference_pose, AppAnchor, AppSpaceBinding, CalibrationError, CalibrationPolicy,
    CalibrationRecord, RuntimeTracking, SourceSpaceBinding,
};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, TryLockError};

pub use socket::{serve_calibration_connection, CalibrationClient, CalibrationListener};
pub use wire::{
    decode_reply, decode_request, encode_reply, encode_request, REQUEST_LEN, RESPONSE_LEN,
};

pub const PROFILE_VERSION: u16 = 1;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BoundTracking {
    pub source: SourceSpaceBinding,
    pub tracking: RuntimeTracking,
}

impl BoundTracking {
    pub fn is_well_formed(self) -> bool {
        self.source.is_well_formed()
            && self.tracking.is_well_formed()
            && self.source.session_id == self.tracking.session_id
            && self.source.generation == self.tracking.reference_space_generation()
    }
}

/// Explicit declared correspondence, not a persisted CalibrationRecord.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CalibrationOffer {
    pub source_anchor: BoundTracking,
    pub target_anchor: AppAnchor,
    pub spatial_revision: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CalibrationRequest {
    pub target: AppSpaceBinding,
    /// Consumed controls include rejected controls; this is not activation.
    pub consumed_spatial_revision: u64,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CalibrationReply {
    pub target: AppSpaceBinding,
    pub publisher_epoch: ServerEpoch,
    pub invalidation_revision: u64,
    pub busy: bool,
    pub latest: Option<BoundTracking>,
    pub offer: Option<CalibrationOffer>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ChannelError {
    Busy,
    Poisoned,
    InvalidBinding,
    ObsoleteSample,
    ObsoleteRevision,
    NoSample,
    Calibration(CalibrationError),
}
impl std::fmt::Display for ChannelError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "calibration channel: {self:?}")
    }
}
impl std::error::Error for ChannelError {}

#[derive(Default)]
struct Value {
    serial: u64,
    target: Option<AppSpaceBinding>,
    latest: Option<BoundTracking>,
    offer: Option<CalibrationOffer>,
    last_revision: u64,
}

/// One inline raw pose plus one explicit control. Every data operation is try-only.
pub struct CalibrationMailbox {
    epoch: ServerEpoch,
    policy: CalibrationPolicy,
    invalidation: AtomicU64,
    value: Mutex<Value>,
}

impl CalibrationMailbox {
    pub fn new(epoch: ServerEpoch, policy: CalibrationPolicy) -> Result<Self, ChannelError> {
        if epoch.is_empty() {
            return Err(ChannelError::InvalidBinding);
        }
        Ok(Self {
            epoch,
            policy,
            invalidation: AtomicU64::new(0),
            value: Mutex::new(Value::default()),
        })
    }

    pub fn epoch(&self) -> ServerEpoch {
        self.epoch
    }

    /// Control-path high-water mark; querying it does not request calibration.
    pub fn last_control_revision(&self) -> Result<u64, ChannelError> {
        Ok(self.lock()?.last_revision)
    }

    /// Revocation does not need the value lock; exhaustion disables publication.
    pub fn invalidate(&self) {
        let _ = self
            .invalidation
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |serial| {
                serial.checked_add(1)
            });
    }

    fn lock(&self) -> Result<MutexGuard<'_, Value>, ChannelError> {
        self.value.try_lock().map_err(|error| match error {
            TryLockError::WouldBlock => ChannelError::Busy,
            TryLockError::Poisoned(_) => ChannelError::Poisoned,
        })
    }

    fn synchronize(&self, value: &mut Value) -> Result<(), ChannelError> {
        let serial = self.invalidation.load(Ordering::Acquire);
        if serial == u64::MAX {
            return Err(ChannelError::Poisoned);
        }
        if value.serial != serial {
            value.latest = None;
            value.offer = None;
            value.target = None;
            value.serial = serial;
        }
        Ok(())
    }

    pub fn try_publish(&self, sample: BoundTracking) -> Result<(), ChannelError> {
        if !sample.is_well_formed()
            || sample.source.publisher_epoch != u128::from_le_bytes(self.epoch.as_bytes())
        {
            return Err(ChannelError::InvalidBinding);
        }
        let mut value = self.lock()?;
        self.synchronize(&mut value)?;
        if let Some(old) = value.latest {
            if old.source != sample.source {
                self.invalidate();
                self.synchronize(&mut value)?;
            } else {
                let delta = sample.tracking.sequence.wrapping_sub(old.tracking.sequence);
                if (delta == 0 && sample != old)
                    || delta >= (1 << 31)
                    || sample.tracking.source.observed_time < old.tracking.source.observed_time
                    || sample.tracking.mapping_revision < old.tracking.mapping_revision
                {
                    return Err(ChannelError::ObsoleteSample);
                }
            }
        }
        value.latest = Some(sample);
        Ok(())
    }

    pub fn negotiated_target(&self) -> Result<Option<AppSpaceBinding>, ChannelError> {
        let mut value = self.lock()?;
        self.synchronize(&mut value)?;
        Ok(value.target)
    }

    /// Caller explicitly declares the PC anchor/time. Never called by publish/poll.
    pub fn request_calibration(
        &self,
        anchor: AppAnchor,
        revision: u64,
        now_pc: TimestampNs,
    ) -> Result<(), ChannelError> {
        let mut value = self.lock()?;
        self.synchronize(&mut value)?;
        self.store_offer(&mut value, anchor, revision, now_pc)
    }

    /// Explicit operator command only: this sample defines a declared head
    /// origin/heading, not an inferred floor. Select the exact pair under one lock.
    pub fn request_head_reference(
        &self,
        position_in_app: [f32; 3],
        revision: u64,
        now_pc: TimestampNs,
    ) -> Result<(), ChannelError> {
        let mut value = self.lock()?;
        self.synchronize(&mut value)?;
        let binding = value.target.ok_or(ChannelError::InvalidBinding)?;
        let source = value.latest.ok_or(ChannelError::NoSample)?;
        self.policy
            .check_source_anchor(source.tracking, now_pc)
            .map_err(ChannelError::Calibration)?;
        let anchor = AppAnchor {
            binding,
            pose: head_reference_pose(source.tracking.source.head.pose, position_in_app)
                .map_err(ChannelError::Calibration)?,
            pose_time_pc: source.tracking.pose_time_pc,
        };
        self.store_offer(&mut value, anchor, revision, now_pc)
    }

    fn store_offer(
        &self,
        value: &mut Value,
        anchor: AppAnchor,
        revision: u64,
        now_pc: TimestampNs,
    ) -> Result<(), ChannelError> {
        if value.target != Some(anchor.binding) {
            return Err(ChannelError::InvalidBinding);
        }
        if revision <= value.last_revision {
            return Err(ChannelError::ObsoleteRevision);
        }
        let source = value.latest.ok_or(ChannelError::NoSample)?;
        CalibrationRecord::solve(
            source.source,
            source.tracking,
            anchor,
            revision,
            now_pc,
            self.policy,
        )
        .map_err(ChannelError::Calibration)?;
        value.offer = Some(CalibrationOffer {
            source_anchor: source,
            target_anchor: anchor,
            spatial_revision: revision,
        });
        value.last_revision = revision;
        Ok(())
    }

    pub fn try_reply(&self, request: CalibrationRequest) -> Result<CalibrationReply, ChannelError> {
        if !request.target.is_well_formed() {
            return Err(ChannelError::InvalidBinding);
        }
        let mut value = match self.lock() {
            Ok(value) => value,
            Err(ChannelError::Busy) => {
                return Ok(CalibrationReply {
                    target: request.target,
                    publisher_epoch: self.epoch,
                    invalidation_revision: self.invalidation.load(Ordering::Acquire),
                    busy: true,
                    latest: None,
                    offer: None,
                })
            }
            Err(error) => return Err(error),
        };
        self.synchronize(&mut value)?;
        if value.target != Some(request.target) {
            // The raw source is target-independent, but controls are not.
            let latest = value.latest;
            self.invalidate();
            self.synchronize(&mut value)?;
            value.latest = latest;
            value.target = Some(request.target);
        }
        value.last_revision = value.last_revision.max(request.consumed_spatial_revision);
        if value
            .offer
            .is_some_and(|offer| offer.spatial_revision <= request.consumed_spatial_revision)
        {
            value.offer = None;
        }
        Ok(CalibrationReply {
            target: request.target,
            publisher_epoch: self.epoch,
            invalidation_revision: value.serial,
            busy: false,
            latest: value.latest,
            offer: value.offer,
        })
    }
}
