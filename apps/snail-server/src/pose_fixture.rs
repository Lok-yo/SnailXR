//! Finite, clearly synthetic pose source for the first host-only PCVR prototype.

use std::io;
use std::time::{Duration, Instant};

use snail_core::{
    ClockDomain, DurationNs, Pose, PoseComponentState, PoseSample, PoseValidity,
    ReferenceSpaceGeneration, SessionId, TimestampNs,
};
use snail_local_ipc::{
    InvalidationReason, PoseSource, PoseUpdate, SlotError, SystemMonotonicClock,
};

use crate::PoseIpcService;

pub const SYNTHETIC_HEAD_POSITION: [f32; 3] = [0.25, 1.6, -0.5];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PoseFixtureReport {
    pub published: u64,
    pub busy: u64,
}

/// Publishes one newest synthetic head at a time. No network or XR device is
/// opened; source space id names the exact controlled application's base space.
pub fn publish_pose_fixture(
    service: &PoseIpcService,
    duration: Duration,
    interval: Duration,
    source_space_id: u64,
) -> io::Result<PoseFixtureReport> {
    if duration.is_zero()
        || duration > Duration::from_secs(600)
        || interval < Duration::from_millis(1)
        || interval > Duration::from_secs(1)
        || source_space_id == 0
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid finite pose fixture limits",
        ));
    }
    let slot = service.slot();
    let clock = SystemMonotonicClock;
    let started = Instant::now();
    let mut report = PoseFixtureReport {
        published: 0,
        busy: 0,
    };
    let mut sequence = 0_u32;
    while started.elapsed() < duration {
        let now = clock.now()?;
        let target = now
            .checked_add(DurationNs::new(10_000_000))
            .ok_or_else(|| io::Error::other("synthetic target time overflow"))?;
        let headset = TimestampNs::new(ClockDomain::Headset, now.as_nanos());
        let update = PoseUpdate {
            source: PoseSource::SyntheticAppSpace,
            source_space_id,
            session_id: SessionId::new(1),
            sequence,
            reference_space_generation: ReferenceSpaceGeneration::INITIAL,
            clock_mapping_revision: 1,
            spatial_transform_revision: 1,
            observed_at_headset: headset,
            pose_time_headset: headset,
            target_display_time_headset: TimestampNs::new(ClockDomain::Headset, target.as_nanos()),
            received_at_pc: now,
            observed_at_pc: now,
            pose_time_pc: now,
            target_display_time_pc: target,
            mapping_uncertainty: DurationNs::ZERO,
            head: PoseSample {
                pose: Pose {
                    position: SYNTHETIC_HEAD_POSITION,
                    orientation: Pose::IDENTITY.orientation,
                    ..Pose::IDENTITY
                },
                validity: PoseValidity {
                    position: PoseComponentState::Tracked,
                    orientation: PoseComponentState::Tracked,
                    linear_velocity_valid: false,
                    angular_velocity_valid: false,
                },
                predicted: false,
            },
        };
        match slot.try_publish(update) {
            Ok(_) => report.published = report.published.saturating_add(1),
            Err(SlotError::Busy) => report.busy = report.busy.saturating_add(1),
            Err(error) => return Err(io::Error::other(error)),
        }
        sequence = sequence.wrapping_add(1);
        std::thread::sleep(interval);
    }
    slot.invalidate(InvalidationReason::ServerStopping);
    Ok(report)
}
