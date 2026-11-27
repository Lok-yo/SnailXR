use snail_core::{
    ClockDomain, DurationNs, Pose, PoseComponentState, PoseSample, PoseValidity,
    ReferenceSpaceGeneration, SessionId, TimestampNs,
};
use snail_local_ipc::{PoseSource, PoseUpdate, ServerEpoch};

pub(crate) fn cached(sequence: u32) -> crate::pose_worker::CachedPose {
    let pc = TimestampNs::new(ClockDomain::Pc, 1_000_000_000);
    let headset = TimestampNs::new(ClockDomain::Headset, 500_000_000);
    crate::pose_worker::CachedPose {
        epoch: ServerEpoch::from_u128(1),
        received_at_worker_ns: pc.as_nanos(),
        update: PoseUpdate {
            source: PoseSource::SyntheticAppSpace,
            source_space_id: 1,
            session_id: SessionId::new(1),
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
        },
    }
}
