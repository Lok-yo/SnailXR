//! Host-only declared correspondence; never a physical calibration approval.

use super::*;
use snail_core::{
    DurationNs, Pose, PoseComponentState, PoseSample, PoseValidity, ReferenceSpaceGeneration,
    SessionId, TimestampNs, TrackingSnapshot,
};
use snail_local_ipc::SystemMonotonicClock;
use snail_openxr_provider::{
    app_space_binding, calibration_revocation_handle, calibration_status, install_calibration,
    last_view_tracking, revoke_calibration, submit_calibrated_tracking, ProviderTrackingError,
};
use snail_runtime::{
    AppAnchor, CalibrationError, CalibrationPolicy, CalibrationRecord, RuntimeTracking,
    SourceSpaceBinding,
};

pub(super) fn sample(sequence: u32) -> Result<RuntimeTracking, String> {
    let observed = SystemMonotonicClock.now().map_err(|e| e.to_string())?;
    let pose_time = observed
        .checked_add(DurationNs::new(10_000_000))
        .ok_or("PC time overflow")?;
    let raw_observed = 1_000_000_000 + u64::from(sequence) * 1_000_000;
    let headset = |nanos| TimestampNs::new(ClockDomain::Headset, nanos);
    Ok(RuntimeTracking {
        session_id: SessionId::new(42),
        sequence,
        source: TrackingSnapshot {
            observed_time: headset(raw_observed),
            pose_time: headset(raw_observed + 10_000_000),
            target_display_time: headset(raw_observed + 10_000_000),
            reference_space_generation: ReferenceSpaceGeneration::INITIAL,
            head: PoseSample {
                pose: Pose {
                    position: [1.0, 1.6, -0.5],
                    ..Pose::IDENTITY
                },
                validity: PoseValidity {
                    position: PoseComponentState::Tracked,
                    orientation: PoseComponentState::Tracked,
                    linear_velocity_valid: false,
                    angular_velocity_valid: false,
                },
                predicted: true,
            },
            controllers: [None; 2],
        },
        received_at_pc: observed,
        observed_at_pc: observed,
        pose_time_pc: pose_time,
        target_display_time_pc: pose_time,
        mapping_revision: 1,
        mapping_uncertainty: DurationNs::new(100_000),
    })
}

fn source(sample: RuntimeTracking) -> SourceSpaceBinding {
    SourceSpaceBinding {
        publisher_epoch: 0x1234,
        session_id: sample.session_id,
        space_id: 1,
        generation: sample.reference_space_generation(),
    }
}

fn record(
    app: &Application,
    target: xr::Space,
    revision: u64,
    sample: RuntimeTracking,
) -> Result<CalibrationRecord, String> {
    let s = std::f32::consts::FRAC_1_SQRT_2;
    CalibrationRecord::solve(
        source(sample),
        sample,
        AppAnchor {
            binding: app_space_binding(app.session, target).map_err(|e| format!("{e:?}"))?,
            pose: Pose {
                position: [0.0, 1.7, -0.5],
                orientation: [0.0, s, 0.0, s],
                ..Pose::IDENTITY
            },
            pose_time_pc: sample.pose_time_pc,
        },
        revision,
        sample.received_at_pc,
        CalibrationPolicy::default(),
    )
    .map_err(|e| e.to_string())
}

fn mapped<T>(value: Result<T, ProviderTrackingError>) -> Result<T, String> {
    value.map_err(|e| e.to_string())
}

fn near(actual: [f32; 3], expected: [f32; 3]) -> Result<(), String> {
    check(
        actual
            .into_iter()
            .zip(expected)
            .all(|(a, e)| (a - e).abs() < 0.00001),
        "calibrated coordinate differs",
    )
}

fn locate(
    app: &Application,
    source: xr::Space,
    base: xr::Space,
    time: TimestampNs,
) -> Result<xr::SpaceLocation, String> {
    let locate: xr::pfn::LocateSpace = app.command(c"xrLocateSpace")?;
    let mut output = xr::SpaceLocation {
        ty: xr::SpaceLocation::TYPE,
        next: ptr::null_mut(),
        location_flags: xr::SpaceLocationFlags::EMPTY,
        pose: identity(),
    };
    let time = xr::Time::from_nanos(i64::try_from(time.as_nanos()).map_err(|e| e.to_string())?);
    // SAFETY: live session spaces and initialized caller-owned output storage.
    success(unsafe { locate(source, base, time, &mut output) })?;
    Ok(output)
}

pub(super) fn run() -> Result<(), String> {
    let app = Application::new(None)?;
    app.begin(true)?;
    let target = app.new_space_at(xr::ReferenceSpaceType::LOCAL, [2.0, 0.0, 3.0])?;
    let view = app.new_space(xr::ReferenceSpaceType::VIEW)?;
    let view_offset = app.new_space_at(xr::ReferenceSpaceType::VIEW, [0.0, 0.0, -0.1])?;
    let binding = app_space_binding(app.session, target).map_err(|e| format!("{e:?}"))?;
    let revocation = calibration_revocation_handle(app.session).map_err(|e| format!("{e:?}"))?;
    check(
        binding.space_id != target.into_raw(),
        "native handle leaked as a logical ID",
    )?;
    expect(
        app_space_binding(app.session, view)
            .err()
            .ok_or("VIEW incorrectly accepted as a calibration base")?,
        xr::Result::ERROR_REFERENCE_SPACE_UNSUPPORTED,
    )?;

    let raw = sample(1)?;
    let s = std::f32::consts::FRAC_1_SQRT_2;
    let tilted = CalibrationRecord::solve(
        source(raw),
        raw,
        AppAnchor {
            binding,
            pose: Pose {
                orientation: [s, 0.0, 0.0, s],
                ..Pose::IDENTITY
            },
            pose_time_pc: raw.pose_time_pc,
        },
        1,
        raw.received_at_pc,
        CalibrationPolicy::default(),
    )
    .map_err(|e| e.to_string())?;
    check(
        install_calibration(app.session, target, tilted)
            == Err(ProviderTrackingError::UpAxisMismatch),
        "LOCAL calibration tilted the gravity axis",
    )?;
    let first = record(&app, target, 1, raw)?;
    mapped(install_calibration(app.session, target, first))?;
    // Installing a transform does not itself install or invent a tracked head.
    let time = xr::Time::from_nanos(raw.pose_time_pc.as_nanos() as i64);
    check(
        app.views_in(app.space, time)?.0 == xr::ViewStateFlags::EMPTY,
        "calibration without input produced tracked views",
    )?;
    mapped(submit_calibrated_tracking(app.session, source(raw), raw))?;
    let (flags, eyes) = app.views_in(app.space, time)?;
    check(
        flags.contains(
            xr::ViewStateFlags::POSITION_TRACKED | xr::ViewStateFlags::ORIENTATION_TRACKED,
        ),
        "tracked provenance lost",
    )?;
    near(
        [
            eyes[0].pose.position.x,
            eyes[0].pose.position.y,
            eyes[0].pose.position.z,
        ],
        [2.0, 1.7, 2.532],
    )?;
    near(
        [
            eyes[1].pose.position.x,
            eyes[1].pose.position.y,
            eyes[1].pose.position.z,
        ],
        [2.0, 1.7, 2.468],
    )?;
    check(
        (eyes[0].pose.orientation.y - std::f32::consts::FRAC_1_SQRT_2).abs() < 0.00001,
        "head rotation was not applied to stereo",
    )?;
    let (_, in_view) = app.views_in(view, time)?;
    near(
        [
            in_view[0].pose.position.x,
            in_view[0].pose.position.y,
            in_view[0].pose.position.z,
        ],
        [-0.032, 0.0, 0.0],
    )?;
    let offset = locate(&app, view_offset, app.space, raw.pose_time_pc)?;
    near(
        [
            offset.pose.position.x,
            offset.pose.position.y,
            offset.pose.position.z,
        ],
        [1.9, 1.7, 2.5],
    )?;

    let mut inferred = sample(2)?;
    app.views_in(app.space, time)?;
    check(
        last_view_tracking(app.session, app.space, time)
            .map_err(|e| format!("{e:?}"))?
            .is_some_and(|s| s.original == raw),
        "view query lost exact raw render provenance",
    )?;
    inferred.source.head.validity.position = PoseComponentState::Valid;
    inferred.mapping_revision = 2;
    mapped(submit_calibrated_tracking(
        app.session,
        source(inferred),
        inferred,
    ))?;
    check(
        last_view_tracking(app.session, app.space, time)
            .map_err(|e| format!("{e:?}"))?
            .is_some_and(|s| s.original == raw),
        "new tracking rewrote an already-rendered view query",
    )?;
    let (flags, _) = app.views_in(
        app.space,
        xr::Time::from_nanos(inferred.pose_time_pc.as_nanos() as i64),
    )?;
    check(
        flags.contains(xr::ViewStateFlags::POSITION_VALID)
            && !flags.contains(xr::ViewStateFlags::POSITION_TRACKED),
        "inferred pose was promoted to tracked",
    )?;
    check(
        calibration_status(app.session)
            .map_err(|e| format!("{e:?}"))?
            .last_installed_revision
            == 1,
        "clock update changed spatial revision",
    )?;

    let mut stale = sample(3)?;
    for timestamp in [
        &mut stale.received_at_pc,
        &mut stale.observed_at_pc,
        &mut stale.pose_time_pc,
        &mut stale.target_display_time_pc,
    ] {
        *timestamp = timestamp
            .checked_sub(DurationNs::new(100_000_000))
            .ok_or("stale fixture time underflow")?;
    }
    stale.mapping_revision = 2;
    check(
        submit_calibrated_tracking(app.session, source(stale), stale)
            == Err(ProviderTrackingError::Calibration(
                CalibrationError::StaleSample,
            )),
        "stale input accepted",
    )?;
    check(
        app.views_in(app.space, time)?.0 == xr::ViewStateFlags::EMPTY,
        "stale input fell back to a synthetic tracked head",
    )?;

    let fresh = sample(4)?;
    mapped(submit_calibrated_tracking(
        app.session,
        source(fresh),
        RuntimeTracking {
            mapping_revision: 2,
            ..fresh
        },
    ))?;
    let mut recentered = sample(5)?;
    recentered.source.reference_space_generation =
        ReferenceSpaceGeneration::new(2).ok_or("bad fixture generation")?;
    check(
        submit_calibrated_tracking(app.session, source(recentered), recentered)
            == Err(ProviderTrackingError::Calibration(
                CalibrationError::SourceChanged,
            )),
        "source recenter did not revoke",
    )?;
    check(
        app.views_in(app.space, time)?.0 == xr::ViewStateFlags::EMPTY,
        "revoked input remained visible",
    )?;
    check(
        install_calibration(app.session, target, first)
            == Err(ProviderTrackingError::Calibration(
                CalibrationError::ObsoleteRevision,
            )),
        "revoked calibration replayed",
    )?;
    mapped(install_calibration(
        app.session,
        target,
        record(&app, target, 2, recentered)?,
    ))?;
    mapped(submit_calibrated_tracking(
        app.session,
        source(recentered),
        recentered,
    ))?;
    check(
        app.views_in(
            app.space,
            xr::Time::from_nanos(recentered.pose_time_pc.as_nanos() as i64),
        )?
        .0
        .contains(xr::ViewStateFlags::POSITION_VALID),
        "explicit fresh rebind failed",
    )?;

    let destroy: xr::pfn::DestroySpace = app.command(c"xrDestroySpace")?;
    // SAFETY: the target is live, distinct from Application's owned query space.
    success(unsafe { destroy(target) })?;
    check(
        !calibration_status(app.session)
            .map_err(|e| format!("{e:?}"))?
            .active,
        "destroyed target remained bound",
    )?;
    check(
        app.views_in(app.space, time)?.0 == xr::ViewStateFlags::EMPTY,
        "target loss fell back to synthetic tracking",
    )?;
    let replacement = app.new_space_at(xr::ReferenceSpaceType::LOCAL, [2.0, 0.0, 3.0])?;
    let replacement_binding =
        app_space_binding(app.session, replacement).map_err(|e| format!("{e:?}"))?;
    check(
        replacement_binding.space_id != binding.space_id
            && replacement_binding.epoch == binding.epoch,
        "logical space ID was reused",
    )?;
    let next = sample(6)?;
    mapped(install_calibration(
        app.session,
        replacement,
        record(&app, replacement, 3, next)?,
    ))?;
    mapped(submit_calibrated_tracking(app.session, source(next), next))?;
    revocation.revoke().map_err(|e| format!("{e:?}"))?;
    check(
        app.views_in(app.space, time)?.0 == xr::ViewStateFlags::EMPTY,
        "disconnect revocation produced synthetic tracking",
    )?;
    let old_binding = replacement_binding;
    app.stop()?;
    drop(app);
    let replacement_session = Application::new(None)?;
    check(
        app_space_binding(replacement_session.session, replacement_session.space)
            .map_err(|e| format!("{e:?}"))?
            .epoch
            != old_binding.epoch,
        "new app session reused its epoch",
    )?;
    replacement_session.begin(true)?;
    check(
        install_calibration(
            replacement_session.session,
            replacement_session.space,
            first,
        ) == Err(ProviderTrackingError::Calibration(
            CalibrationError::TargetChanged,
        )),
        "old target binding was accepted in a new session",
    )?;
    let new_sample = sample(7)?;
    let new_record = record(
        &replacement_session,
        replacement_session.space,
        1,
        new_sample,
    )?;
    mapped(install_calibration(
        replacement_session.session,
        replacement_session.space,
        new_record,
    ))?;
    mapped(submit_calibrated_tracking(
        replacement_session.session,
        source(new_sample),
        new_sample,
    ))?;
    // Exercise a calibrated replacement, not default synthetic fallback.
    revocation.revoke().map_err(|e| format!("{e:?}"))?;
    check(
        replacement_session
            .views_in(
                replacement_session.space,
                xr::Time::from_nanos(new_sample.pose_time_pc.as_nanos() as i64),
            )?
            .0
            .contains(xr::ViewStateFlags::POSITION_VALID),
        "old revocation capability affected a new session",
    )?;
    revoke_calibration(replacement_session.session).map_err(|e| format!("{e:?}"))?;
    replacement_session.stop()?;
    check(
        install_calibration(
            replacement_session.session,
            replacement_session.space,
            new_record,
        ) == Err(ProviderTrackingError::Runtime(
            xr::Result::ERROR_SESSION_NOT_RUNNING,
        )),
        "stopped session accepted a calibration",
    )?;
    check(
        replacement_session
            .views_in(
                replacement_session.space,
                xr::Time::from_nanos(new_sample.pose_time_pc.as_nanos() as i64),
            )?
            .0
            == xr::ViewStateFlags::EMPTY,
        "stopped session returned calibrated views",
    )?;
    println!("CALIBRATION_CHECK passed: explicit host anchors; rotated stereo/VIEW offsets; inferred flags; stale rejection; clock/spatial independence; recenter rebind; target/session replacement; no synthetic fallback. Physical Quest alignment NOT validated.");
    Ok(())
}
