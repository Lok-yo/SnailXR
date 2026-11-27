use super::*;
use snail_core::{ControllerId, PoseComponentState, PoseValidity, TrackingSnapshot};

fn pc(nanos: u64) -> TimestampNs {
    TimestampNs::new(ClockDomain::Pc, nanos)
}
fn headset(nanos: u64) -> TimestampNs {
    TimestampNs::new(ClockDomain::Headset, nanos)
}

fn bindings() -> (SourceSpaceBinding, AppSpaceBinding) {
    (
        SourceSpaceBinding {
            publisher_epoch: 10,
            session_id: SessionId::new(7),
            space_id: 1,
            generation: ReferenceSpaceGeneration::INITIAL,
        },
        AppSpaceBinding {
            epoch: 20,
            space_id: 4,
            generation: ReferenceSpaceGeneration::INITIAL,
        },
    )
}

fn tracking(sequence: u32) -> RuntimeTracking {
    let head = PoseSample {
        pose: Pose {
            position: [1.0, 1.6, -0.5],
            ..Pose::IDENTITY
        },
        validity: PoseValidity {
            position: PoseComponentState::Tracked,
            orientation: PoseComponentState::Tracked,
            linear_velocity_valid: true,
            angular_velocity_valid: true,
        },
        predicted: true,
    };
    RuntimeTracking {
        session_id: bindings().0.session_id,
        sequence,
        source: TrackingSnapshot {
            observed_time: headset(100_000_000),
            pose_time: headset(110_000_000),
            target_display_time: headset(110_000_000),
            reference_space_generation: ReferenceSpaceGeneration::INITIAL,
            head,
            controllers: [
                Some(ControllerPoseSample {
                    controller_id: ControllerId::new(1),
                    pose: head,
                }),
                None,
            ],
        },
        received_at_pc: pc(1_001_000_000),
        observed_at_pc: pc(1_000_000_000),
        pose_time_pc: pc(1_010_000_000),
        target_display_time_pc: pc(1_010_000_000),
        mapping_revision: 1,
        mapping_uncertainty: DurationNs::new(500_000),
    }
}

fn record(revision: u64, sample: RuntimeTracking) -> CalibrationRecord {
    let s = std::f32::consts::FRAC_1_SQRT_2;
    CalibrationRecord::solve(
        bindings().0,
        sample,
        AppAnchor {
            binding: bindings().1,
            pose: Pose {
                position: [0.0, 1.6, -0.5],
                orientation: [0.0, s, 0.0, s],
                ..Pose::IDENTITY
            },
            pose_time_pc: sample.pose_time_pc,
        },
        revision,
        sample.received_at_pc,
        CalibrationPolicy::default(),
    )
    .unwrap()
}

fn installed() -> CalibrationSlot {
    let mut slot = CalibrationSlot::new(CalibrationPolicy::default());
    slot.install(record(1, tracking(1)), bindings().1, pc(1_001_000_000))
        .unwrap();
    slot
}

#[test]
fn explicit_head_reference_removes_heading_without_tilting_up_or_guessing_height() {
    let rotation = RigidTransform::new([0.0; 3], [0.0, 0.5, 0.0, 3.0_f32.sqrt() / 2.0])
        .unwrap()
        .compose(RigidTransform::new([0.0; 3], [0.2_f32.sin(), 0.0, 0.0, 0.2_f32.cos()]).unwrap())
        .unwrap()
        .compose(RigidTransform::new([0.0; 3], [0.0, 0.0, 0.1_f32.sin(), 0.1_f32.cos()]).unwrap())
        .unwrap();
    let mut sample = tracking(1);
    sample.source.head.pose.orientation = rotation.to_pose().unwrap().orientation;
    let target = head_reference_pose(sample.source.head.pose, [0.0; 3]).unwrap();
    assert_eq!(target.position, [0.0; 3]); // Declared head origin, not guessed floor.
    let reference = CalibrationRecord::solve(
        bindings().0,
        sample,
        AppAnchor {
            binding: bindings().1,
            pose: target,
            pose_time_pc: sample.pose_time_pc,
        },
        1,
        sample.received_at_pc,
        CalibrationPolicy::default(),
    )
    .unwrap();
    let q = reference.transform().to_pose().unwrap().orientation;
    assert!(q[0].abs() < 0.00001 && q[2].abs() < 0.00001);
    let direction = RigidTransform::new([0.0; 3], target.orientation)
        .unwrap()
        .compose(RigidTransform::new([0.0, 0.0, -1.0], Pose::IDENTITY.orientation).unwrap())
        .unwrap()
        .to_pose()
        .unwrap()
        .position;
    assert!(direction[0].abs() < 0.00001 && direction[2] < 0.0);
    assert!(direction[1].abs() > 0.1); // Pitch is retained, not flattened.
    let mut flipped = sample.source.head.pose;
    flipped.orientation = flipped.orientation.map(|v| -v);
    let alternate = head_reference_pose(flipped, [0.0; 3]).unwrap();
    assert!(alternate
        .orientation
        .into_iter()
        .zip(target.orientation)
        .all(|(a, b)| (a + b).abs() < 0.00001));
}

#[test]
fn head_reference_rejects_vertical_heading_and_nonfinite_declarations() {
    let s = std::f32::consts::FRAC_1_SQRT_2;
    assert_eq!(
        head_reference_pose(
            Pose {
                orientation: [s, 0.0, 0.0, s],
                ..Pose::IDENTITY
            },
            [0.0; 3]
        ),
        Err(CalibrationError::InvalidHead)
    );
    assert!(head_reference_pose(Pose::IDENTITY, [f32::NAN, 0.0, 0.0]).is_err());
    assert!(head_reference_pose(
        Pose {
            orientation: [0.0; 4],
            ..Pose::IDENTITY
        },
        [0.0; 3]
    )
    .is_err());
}

#[test]
fn explicit_anchor_maps_head_and_controllers_without_losing_raw_provenance() {
    let raw = tracking(1);
    let mut slot = installed();
    slot.submit(bindings().0, raw, raw.received_at_pc).unwrap();
    let output = slot
        .latest_at(bindings().1, pc(1_002_000_000), raw.target_display_time_pc)
        .unwrap();
    assert_eq!(output.original, raw);
    assert_eq!(output.head_in_app_space.validity, raw.source.head.validity);
    assert_eq!(
        output.head_in_app_space.predicted,
        raw.source.head.predicted
    );
    for (actual, expected) in output
        .head_in_app_space
        .pose
        .position
        .into_iter()
        .zip([0.0, 1.6, -0.5])
    {
        assert!((actual - expected).abs() < 0.00001);
    }
    assert_eq!(
        output.controllers_in_app_space[0].unwrap().pose,
        output.head_in_app_space
    );
    assert_eq!(output.controllers_in_app_space[1], None);
    assert_eq!(record(1, raw).version(), CALIBRATION_RECORD_VERSION);
}

#[test]
fn newer_clock_estimates_do_not_recalibrate_space_or_require_mapped_time_monotonicity() {
    let mut slot = installed();
    slot.submit(bindings().0, tracking(1), pc(1_001_000_000))
        .unwrap();
    let mut newer = tracking(2);
    newer.mapping_revision = 2;
    newer.source.observed_time = headset(101_000_000);
    newer.source.pose_time = headset(111_000_000);
    newer.source.target_display_time = headset(111_000_000);
    newer.observed_at_pc = pc(999_900_000);
    newer.pose_time_pc = pc(1_009_900_000);
    newer.target_display_time_pc = newer.pose_time_pc;
    slot.submit(bindings().0, newer, newer.received_at_pc)
        .unwrap();
    let output = slot
        .latest_at(bindings().1, newer.received_at_pc, newer.pose_time_pc)
        .unwrap();
    assert_eq!(output.spatial_revision, 1);
    assert_eq!(output.original.mapping_revision, 2);
    let mut old_clock = tracking(3);
    old_clock.source.observed_time = headset(102_000_000);
    assert_eq!(
        slot.submit(bindings().0, old_clock, old_clock.received_at_pc),
        Err(CalibrationError::ObsoleteSample)
    );
    assert!(slot.status().sample_retained);
}

#[test]
fn source_epoch_space_session_and_recenter_changes_revoke_until_explicit_rebind() {
    for changed in [
        SourceSpaceBinding {
            publisher_epoch: 11,
            ..bindings().0
        },
        SourceSpaceBinding {
            space_id: 2,
            ..bindings().0
        },
        SourceSpaceBinding {
            session_id: SessionId::new(8),
            ..bindings().0
        },
        SourceSpaceBinding {
            generation: ReferenceSpaceGeneration::new(2).unwrap(),
            ..bindings().0
        },
    ] {
        let mut slot = installed();
        assert_eq!(
            slot.submit(changed, tracking(1), pc(1_001_000_000)),
            Err(CalibrationError::SourceChanged)
        );
        assert!(!slot.status().active);
        assert_eq!(
            slot.submit(bindings().0, tracking(2), pc(1_001_000_000)),
            Err(CalibrationError::NotCalibrated)
        );
        assert_eq!(
            slot.install(record(1, tracking(2)), bindings().1, pc(1_001_000_000)),
            Err(CalibrationError::ObsoleteRevision)
        );
        slot.install(record(2, tracking(2)), bindings().1, pc(1_001_000_000))
            .unwrap();
        slot.submit(bindings().0, tracking(2), pc(1_001_000_000))
            .unwrap();
    }
}

#[test]
fn a_raw_generation_or_session_mismatch_also_revokes() {
    for session_changed in [false, true] {
        let mut slot = installed();
        let mut raw = tracking(1);
        if session_changed {
            raw.session_id = SessionId::new(8);
        } else {
            raw.source.reference_space_generation = ReferenceSpaceGeneration::new(2).unwrap();
        }
        assert_eq!(
            slot.submit(bindings().0, raw, raw.received_at_pc),
            Err(CalibrationError::SourceChanged)
        );
        assert!(!slot.status().active);
    }
}

#[test]
fn target_epoch_id_or_generation_change_revokes() {
    for target in [
        AppSpaceBinding {
            epoch: 21,
            ..bindings().1
        },
        AppSpaceBinding {
            space_id: 5,
            ..bindings().1
        },
        AppSpaceBinding {
            generation: ReferenceSpaceGeneration::new(2).unwrap(),
            ..bindings().1
        },
    ] {
        let mut slot = installed();
        assert_eq!(
            slot.latest_at(target, pc(1_001_000_000), tracking(1).pose_time_pc),
            Err(CalibrationError::TargetChanged)
        );
        assert!(!slot.status().active);
    }
}

#[test]
fn stale_future_uncertain_and_display_mismatched_samples_are_not_consumed() {
    let mut stale = installed();
    stale
        .submit(bindings().0, tracking(1), pc(1_001_000_000))
        .unwrap();
    assert_eq!(
        stale.latest_at(bindings().1, pc(1_051_000_000), tracking(1).pose_time_pc),
        Err(CalibrationError::StaleSample)
    );
    assert!(!stale.status().sample_retained);
    assert!(stale.status().active);

    let mut future = installed();
    assert_eq!(
        future.submit(bindings().0, tracking(1), pc(997_000_000)),
        Err(CalibrationError::FutureSample)
    );
    let mut uncertain = tracking(1);
    uncertain.mapping_uncertainty = DurationNs::new(2_000_001);
    assert_eq!(
        installed().submit(bindings().0, uncertain, uncertain.received_at_pc),
        Err(CalibrationError::UncertainClock)
    );
    let mut display = installed();
    display
        .submit(bindings().0, tracking(1), pc(1_001_000_000))
        .unwrap();
    assert_eq!(
        display.latest_at(bindings().1, pc(1_001_000_000), pc(1_040_000_000)),
        Err(CalibrationError::DisplayTimeMismatch)
    );
}

#[test]
fn no_clock_domain_guess_or_inconsistent_mapping_is_accepted() {
    let mut malformed = tracking(1);
    malformed.pose_time_pc = headset(110_000_000);
    assert_eq!(
        installed().submit(bindings().0, malformed, pc(1_001_000_000)),
        Err(CalibrationError::MalformedTracking)
    );
    malformed = tracking(1);
    malformed.pose_time_pc = pc(1_011_000_000);
    assert_eq!(
        installed().submit(bindings().0, malformed, pc(1_001_000_000)),
        Err(CalibrationError::MalformedTracking)
    );
}

#[test]
fn anchors_need_explicit_fresh_tracked_correspondence() {
    let mut raw = tracking(1);
    raw.source.head.validity.position = PoseComponentState::Valid;
    let anchor = AppAnchor {
        binding: bindings().1,
        pose: Pose::IDENTITY,
        pose_time_pc: raw.pose_time_pc,
    };
    assert_eq!(
        CalibrationRecord::solve(
            bindings().0,
            raw,
            anchor,
            1,
            raw.received_at_pc,
            CalibrationPolicy::default()
        ),
        Err(CalibrationError::InvalidHead)
    );
    assert_eq!(
        CalibrationRecord::solve(
            bindings().0,
            tracking(1),
            AppAnchor {
                pose_time_pc: pc(970_000_000),
                ..anchor
            },
            1,
            pc(1_001_000_000),
            CalibrationPolicy::default()
        ),
        Err(CalibrationError::AnchorTimeMismatch)
    );
    assert_eq!(
        installed().install(record(2, tracking(1)), bindings().1, pc(1_051_000_000)),
        Err(CalibrationError::StaleSample)
    );
}

#[test]
fn a_fresh_observation_cannot_authorize_a_remote_far_future_pose() {
    let mut far_future = tracking(1);
    far_future.source.pose_time = headset(200_000_000);
    far_future.source.target_display_time = far_future.source.pose_time;
    far_future.pose_time_pc = pc(1_100_000_000);
    far_future.target_display_time_pc = far_future.pose_time_pc;
    assert_eq!(
        installed().submit(bindings().0, far_future, far_future.received_at_pc),
        Err(CalibrationError::FutureSample)
    );
    assert_eq!(
        CalibrationPolicy::default().check_source_anchor(far_future, far_future.received_at_pc),
        Err(CalibrationError::FutureSample)
    );
}

#[test]
fn inferred_samples_and_missing_or_invalid_controllers_do_not_become_tracked() {
    let mut raw = tracking(1);
    raw.source.head.validity.position = PoseComponentState::Valid;
    raw.source.controllers[0].as_mut().unwrap().pose.validity = PoseValidity::INVALID;
    let mut slot = installed();
    slot.submit(bindings().0, raw, raw.received_at_pc).unwrap();
    let output = slot
        .latest_at(bindings().1, raw.received_at_pc, raw.pose_time_pc)
        .unwrap();
    assert_eq!(
        output.head_in_app_space.validity.position,
        PoseComponentState::Valid
    );
    assert_eq!(
        output.controllers_in_app_space[0].unwrap().pose.validity,
        PoseValidity::INVALID
    );
    assert_eq!(output.controllers_in_app_space[1], None);
    let mut corrupt = tracking(2);
    corrupt.source.controllers[0]
        .as_mut()
        .unwrap()
        .pose
        .pose
        .position[0] = f32::NAN;
    slot.submit(bindings().0, corrupt, corrupt.received_at_pc)
        .unwrap();
    assert!(slot
        .latest_at(bindings().1, corrupt.received_at_pc, corrupt.pose_time_pc)
        .unwrap()
        .controllers_in_app_space[0]
        .is_none());
}

#[test]
fn newest_only_includes_sequence_wraparound_without_fifo_or_duplicate_replay() {
    let mut slot = installed();
    slot.submit(bindings().0, tracking(u32::MAX), pc(1_001_000_000))
        .unwrap();
    slot.submit(bindings().0, tracking(0), pc(1_001_000_000))
        .unwrap();
    assert_eq!(
        slot.submit(bindings().0, tracking(u32::MAX), pc(1_001_000_000)),
        Err(CalibrationError::ObsoleteSample)
    );
    assert_eq!(
        slot.submit(bindings().0, tracking(0), pc(1_001_000_000)),
        Err(CalibrationError::ObsoleteSample)
    );
    assert_eq!(
        slot.latest_at(bindings().1, pc(1_001_000_000), tracking(0).pose_time_pc)
            .unwrap()
            .original
            .sequence,
        0
    );
    slot.revoke();
    assert_eq!(
        slot.install(record(1, tracking(1)), bindings().1, pc(1_001_000_000)),
        Err(CalibrationError::ObsoleteRevision)
    );
}
