use super::*;
use snail_core::{
    ClockDomain, ControllerId, ControllerPoseSample, DurationNs, Pose, PoseComponentState,
    PoseSample, PoseValidity, ReferenceSpaceGeneration, SessionId, TimestampNs, TrackingSnapshot,
};
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::sync::{atomic::AtomicBool, Arc};
use std::time::{Duration, Instant};

fn epoch() -> ServerEpoch {
    ServerEpoch::from_u128(11)
}
fn target() -> AppSpaceBinding {
    AppSpaceBinding {
        epoch: 22,
        space_id: 3,
        generation: ReferenceSpaceGeneration::INITIAL,
    }
}
fn sample(sequence: u32) -> BoundTracking {
    let pc = TimestampNs::new(ClockDomain::Pc, 1_000_000_000 + u64::from(sequence) * 1000);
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
    let observed = TimestampNs::new(
        ClockDomain::Headset,
        500_000_000 + u64::from(sequence) * 1000,
    );
    let evaluated = observed.checked_add(DurationNs::new(10_000_000)).unwrap();
    BoundTracking {
        source: SourceSpaceBinding {
            publisher_epoch: 11,
            session_id: SessionId::new(42),
            space_id: 1,
            generation: ReferenceSpaceGeneration::INITIAL,
        },
        tracking: RuntimeTracking {
            session_id: SessionId::new(42),
            sequence,
            source: TrackingSnapshot {
                observed_time: observed,
                pose_time: evaluated,
                target_display_time: evaluated,
                reference_space_generation: ReferenceSpaceGeneration::INITIAL,
                head,
                controllers: [
                    Some(ControllerPoseSample {
                        controller_id: ControllerId::new(1),
                        pose: head,
                    }),
                    Some(ControllerPoseSample {
                        controller_id: ControllerId::new(2),
                        pose: head,
                    }),
                ],
            },
            received_at_pc: pc,
            observed_at_pc: pc,
            pose_time_pc: pc.checked_add(DurationNs::new(10_000_000)).unwrap(),
            target_display_time_pc: pc.checked_add(DurationNs::new(10_000_000)).unwrap(),
            mapping_revision: 1,
            mapping_uncertainty: DurationNs::new(100_000),
        },
    }
}
fn request(ack: u64) -> CalibrationRequest {
    CalibrationRequest {
        target: target(),
        consumed_spatial_revision: ack,
    }
}
fn anchor(raw: BoundTracking) -> AppAnchor {
    AppAnchor {
        binding: target(),
        pose: Pose {
            position: [0.0, 1.7, -0.5],
            ..Pose::IDENTITY
        },
        pose_time_pc: raw.tracking.pose_time_pc,
    }
}

#[test]
fn operator_head_reference_selects_one_exact_source_pair_and_rechecks_guards() {
    let mailbox = CalibrationMailbox::new(epoch(), CalibrationPolicy::default()).unwrap();
    let raw = sample(1);
    mailbox.try_publish(raw).unwrap();
    assert_eq!(
        mailbox.request_head_reference([0.0; 3], 1, raw.tracking.received_at_pc),
        Err(ChannelError::InvalidBinding)
    );
    assert!(mailbox.try_reply(request(0)).unwrap().offer.is_none());
    mailbox
        .request_head_reference([0.0; 3], 1, raw.tracking.received_at_pc)
        .unwrap();
    let offer = mailbox.try_reply(request(0)).unwrap().offer.unwrap();
    assert_eq!(offer.source_anchor, raw);
    assert_eq!(offer.target_anchor.pose.position, [0.0; 3]);
    assert_eq!(offer.target_anchor.pose_time_pc, raw.tracking.pose_time_pc);
    assert_eq!(
        mailbox.request_head_reference([0.0; 3], 1, raw.tracking.received_at_pc),
        Err(ChannelError::ObsoleteRevision)
    );
    assert!(mailbox
        .request_head_reference(
            [0.0; 3],
            2,
            raw.tracking
                .received_at_pc
                .checked_add(DurationNs::new(60_000_000))
                .unwrap()
        )
        .is_err());
    mailbox.invalidate();
    assert!(mailbox
        .request_head_reference([0.0; 3], 2, raw.tracking.received_at_pc)
        .is_err());
}

#[test]
fn strict_wire_preserves_all_times_validity_velocities_and_controllers() {
    let mut raw = sample(3);
    raw.tracking.source.controllers[0]
        .as_mut()
        .unwrap()
        .pose
        .validity
        .position = PoseComponentState::Valid;
    raw.tracking.source.head.pose.angular_velocity = [0.1, 0.2, 0.3];
    let reply = CalibrationReply {
        target: target(),
        publisher_epoch: epoch(),
        invalidation_revision: 9,
        busy: false,
        latest: Some(raw),
        offer: Some(CalibrationOffer {
            source_anchor: raw,
            target_anchor: anchor(raw),
            spatial_revision: 7,
        }),
    };
    let bytes = encode_reply(reply).unwrap();
    assert_eq!(decode_reply(&bytes).unwrap(), reply);
    assert_eq!(
        decode_request(&encode_request(request(7)).unwrap()).unwrap(),
        request(7)
    );
    for index in [0, 4, 6, 9, 1023] {
        let mut bad = bytes;
        bad[index] ^= 0x80;
        assert!(decode_reply(&bad).is_err());
    }
    let mut bad = bytes;
    bad[40..56].copy_from_slice(&ServerEpoch::from_u128(99).as_bytes());
    assert!(decode_reply(&bad).is_err());
    let mut bad = bytes;
    bad[8] |= 4;
    assert!(decode_reply(&bad).is_err());
    let mut bad = encode_request(request(0)).unwrap();
    bad[63] = 1;
    assert!(decode_request(&bad).is_err());
    let mut bad = reply;
    bad.offer.as_mut().unwrap().target_anchor.binding.epoch += 1;
    assert!(encode_reply(bad).is_err());
}

#[test]
fn poses_never_auto_calibrate_and_controls_are_explicit_monotonic_and_acknowledged() {
    let mailbox = CalibrationMailbox::new(epoch(), CalibrationPolicy::default()).unwrap();
    let raw = sample(1);
    mailbox.try_publish(raw).unwrap();
    assert_eq!(
        mailbox.request_calibration(anchor(raw), 1, raw.tracking.received_at_pc),
        Err(ChannelError::InvalidBinding)
    );
    let reply = mailbox.try_reply(request(0)).unwrap();
    assert_eq!(reply.latest, Some(raw));
    assert!(reply.offer.is_none());
    mailbox
        .request_calibration(anchor(raw), 1, raw.tracking.received_at_pc)
        .unwrap();
    assert_eq!(
        mailbox
            .try_reply(request(0))
            .unwrap()
            .offer
            .unwrap()
            .source_anchor,
        raw
    );
    assert!(mailbox.try_reply(request(1)).unwrap().offer.is_none());
    assert_eq!(
        mailbox.request_calibration(anchor(raw), 1, raw.tracking.received_at_pc),
        Err(ChannelError::ObsoleteRevision)
    );
    assert_eq!(
        mailbox.request_calibration(
            anchor(raw),
            2,
            raw.tracking
                .received_at_pc
                .checked_add(DurationNs::new(60_000_000))
                .unwrap()
        ),
        Err(ChannelError::Calibration(CalibrationError::StaleSample))
    );
    let mut uncertain = sample(2);
    uncertain.tracking.mapping_uncertainty = DurationNs::new(2_000_001);
    mailbox.try_publish(uncertain).unwrap();
    assert_eq!(
        mailbox.request_calibration(anchor(uncertain), 2, uncertain.tracking.received_at_pc),
        Err(ChannelError::Calibration(CalibrationError::UncertainClock))
    );
}

#[test]
fn invalidation_survives_an_occupied_mutex_and_exhaustion_never_wraps() {
    let mailbox = CalibrationMailbox::new(epoch(), CalibrationPolicy::default()).unwrap();
    mailbox.try_publish(sample(1)).unwrap();
    let serial = mailbox.try_reply(request(0)).unwrap().invalidation_revision;
    let guard = mailbox.value.lock().unwrap();
    mailbox.invalidate();
    let busy = mailbox.try_reply(request(0)).unwrap();
    assert!(busy.busy);
    assert!(busy.latest.is_none());
    assert!(busy.invalidation_revision > serial);
    assert_eq!(mailbox.try_publish(sample(2)), Err(ChannelError::Busy));
    drop(guard);
    let cleared = mailbox.try_reply(request(0)).unwrap();
    assert!(cleared.latest.is_none());
    assert!(cleared.offer.is_none());
    mailbox.invalidation.store(u64::MAX, Ordering::Release);
    mailbox.invalidate();
    assert_eq!(mailbox.invalidation.load(Ordering::Acquire), u64::MAX);
    assert_eq!(mailbox.try_publish(sample(3)), Err(ChannelError::Poisoned));
}

#[test]
fn source_and_target_replacement_revoke_controls_and_older_poses_cannot_replace_newer() {
    let mailbox = CalibrationMailbox::new(epoch(), CalibrationPolicy::default()).unwrap();
    let raw = sample(2);
    mailbox.try_publish(raw).unwrap();
    mailbox.try_reply(request(0)).unwrap();
    mailbox
        .request_calibration(anchor(raw), 1, raw.tracking.received_at_pc)
        .unwrap();
    assert_eq!(
        mailbox.try_publish(sample(1)),
        Err(ChannelError::ObsoleteSample)
    );
    let mut changed = sample(3);
    changed.source.generation = ReferenceSpaceGeneration::new(2).unwrap();
    changed.tracking.source.reference_space_generation = changed.source.generation;
    mailbox.try_publish(changed).unwrap();
    let reply = mailbox.try_reply(request(1)).unwrap();
    assert!(reply.offer.is_none());
    assert_eq!(reply.latest, Some(changed));
    mailbox
        .request_calibration(anchor(changed), 2, changed.tracking.received_at_pc)
        .unwrap();
    let mut replaced = request(2);
    replaced.target.epoch += 1;
    assert!(mailbox.try_reply(replaced).unwrap().offer.is_none());
    assert_eq!(
        mailbox.request_calibration(anchor(changed), 3, changed.tracking.received_at_pc),
        Err(ChannelError::InvalidBinding)
    );
}

#[test]
fn newer_clock_estimates_may_shift_pc_time_backwards_without_reordering_raw_observations() {
    let mailbox = CalibrationMailbox::new(epoch(), CalibrationPolicy::default()).unwrap();
    let mut first = sample(10);
    first.tracking.sequence = u32::MAX;
    mailbox.try_publish(first).unwrap();
    let mut next = sample(11);
    next.tracking.sequence = 0;
    next.tracking.mapping_revision = 2;
    next.tracking.observed_at_pc = next
        .tracking
        .observed_at_pc
        .checked_sub(DurationNs::new(5000))
        .unwrap();
    next.tracking.pose_time_pc = next
        .tracking
        .pose_time_pc
        .checked_sub(DurationNs::new(5000))
        .unwrap();
    next.tracking.target_display_time_pc = next
        .tracking
        .target_display_time_pc
        .checked_sub(DurationNs::new(5000))
        .unwrap();
    mailbox.try_publish(next).unwrap();
    assert_eq!(mailbox.try_reply(request(0)).unwrap().latest, Some(next));
}

#[test]
fn truncated_and_trickling_replies_are_bounded_by_the_whole_exchange() {
    for trickle in [false, true] {
        let (client, mut peer) = UnixStream::pair().unwrap();
        let thread = std::thread::spawn(move || {
            let mut request = [0; REQUEST_LEN];
            peer.read_exact(&mut request).unwrap();
            for _ in 0..10 {
                if peer.write_all(&[0]).is_err() {
                    break;
                }
                if !trickle {
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        });
        let mut client = CalibrationClient::from_stream(client).unwrap();
        let started = Instant::now();
        assert!(client.poll(request(0), Duration::from_millis(30)).is_err());
        assert!(started.elapsed() < Duration::from_millis(500));
        drop(client);
        thread.join().unwrap();
    }
}

#[test]
fn connection_loss_invalidates_the_mailbox() {
    let mailbox = Arc::new(CalibrationMailbox::new(epoch(), CalibrationPolicy::default()).unwrap());
    let (client, peer) = UnixStream::pair().unwrap();
    let worker_mailbox = mailbox.clone();
    let thread = std::thread::spawn(move || {
        serve_calibration_connection(
            peer,
            &worker_mailbox,
            &AtomicBool::new(false),
            Duration::from_millis(100),
        )
        .unwrap()
    });
    let mut client = CalibrationClient::from_stream(client).unwrap();
    client.poll(request(0), Duration::from_millis(100)).unwrap();
    mailbox.try_publish(sample(1)).unwrap();
    assert!(client
        .poll(request(0), Duration::from_millis(100))
        .unwrap()
        .latest
        .is_some());
    drop(client);
    assert_eq!(thread.join().unwrap(), 2);
    assert_eq!(mailbox.negotiated_target().unwrap(), None);
    assert!(mailbox.try_reply(request(0)).unwrap().latest.is_none());
}

#[test]
fn private_listener_refuses_existing_or_public_paths_and_keeps_replacement_inodes() {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
    use std::os::unix::net::UnixListener;
    let suffix = u128::from_le_bytes(ServerEpoch::generate().unwrap().as_bytes());
    let directory =
        std::env::temp_dir().join(format!("sx-cal-socket-{}-{suffix:x}", std::process::id()));
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&directory)
        .unwrap();
    let socket = directory.join("cal.sock");
    let owned = CalibrationListener::bind(&socket).unwrap();
    assert_eq!(std::fs::metadata(&socket).unwrap().mode() & 0o777, 0o600);
    assert!(CalibrationListener::bind(&socket).is_err());
    let moved = directory.join("moved.sock");
    std::fs::rename(&socket, &moved).unwrap();
    let replacement = UnixListener::bind(&socket).unwrap();
    let inode = std::fs::metadata(&socket).unwrap().ino();
    drop(owned);
    assert_eq!(std::fs::metadata(&socket).unwrap().ino(), inode);
    drop(replacement);
    std::fs::remove_file(&socket).unwrap();
    std::fs::remove_file(&moved).unwrap();
    std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert!(CalibrationListener::bind(&socket).is_err());
    std::fs::remove_dir(&directory).unwrap();
}
