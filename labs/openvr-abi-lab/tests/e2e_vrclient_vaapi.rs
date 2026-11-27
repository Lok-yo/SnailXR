use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use openvr_abi_lab::{workspace_root, OPENVR_ABI_PROBE_BIN};
use snail_core::{
    ClockDomain, DurationNs, FrameId, Pose, PoseComponentState, PoseSample, PoseValidity,
    ReferenceSpaceGeneration, SessionId, TimestampNs,
};
use snail_gpu::{
    rgba_stereo_to_nv12, verify_avc_bt709_vui, verify_finite_avc_decode, EncodedAccessUnit,
    EncoderFrame, EncoderReport, GpuDevice, HardwareAvcBackend, ZeroCopyVideoSession,
};
use snail_local_ipc::{
    bind_v2_listener, serve_v2_connection_until, touch_plus_buttons, FrameClientMessage,
    FrameIpcListener, LatestPoseInputSlot, PoseSource, PoseUpdate, ServerEpoch,
    ServerFrameFeedbackMsg, SubmitEyeMsg, TouchPlusControllerState,
};

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(prefix: &str) -> io::Result<Self> {
        let nanos = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let path = std::env::temp_dir().join(format!("{prefix}_{}_{}", std::process::id(), nanos));
        fs::create_dir_all(&path)?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700))?;
        Ok(Self { path })
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn find_or_build_vrclient_so(temp_target: &Path) -> PathBuf {
    let root = workspace_root();
    let newest_src = newest_mtime(&root.join("crates/snail-vrclient/src"));
    for rel in [
        "target/debug/libsnail_vrclient.so",
        "target/release/libsnail_vrclient.so",
    ] {
        let candidate = root.join(rel);
        if let Ok(meta) = fs::metadata(&candidate) {
            if let (Ok(so_mtime), Some(src_mtime)) = (meta.modified(), newest_src) {
                if so_mtime >= src_mtime {
                    return candidate;
                }
            } else {
                return candidate;
            }
        }
    }
    let status = Command::new("cargo")
        .current_dir(&root)
        .args(["build", "-p", "snail-vrclient", "--target-dir"])
        .arg(temp_target)
        .status()
        .expect("invoke cargo build -p snail-vrclient");
    assert!(status.success(), "cargo build -p snail-vrclient failed");
    temp_target.join("debug/libsnail_vrclient.so")
}

fn newest_mtime(dir: &Path) -> Option<SystemTime> {
    let mut best: Option<SystemTime> = None;
    let entries = fs::read_dir(dir).ok()?;
    for entry in entries.flatten() {
        let path = entry.path();
        let t = if path.is_dir() {
            newest_mtime(&path)
        } else {
            fs::metadata(&path).and_then(|m| m.modified()).ok()
        };
        if let Some(ts) = t {
            best = Some(match best {
                Some(prev) if prev >= ts => prev,
                _ => ts,
            });
        }
    }
    best
}

fn write_test_manifest(dir: &Path) -> io::Result<PathBuf> {
    let binding_path = dir.join("bindings_oculus_touch.json");
    fs::write(
        &binding_path,
        r#"{
            "bindings": {
                "/actions/main": {
                    "sources": [
                        {
                            "path": "/user/hand/left/input/trigger",
                            "mode": "trigger",
                            "inputs": {
                                "click": {"output": "/actions/main/in/Fire"},
                                "pull": {"output": "/actions/main/in/Pull"}
                            }
                        },
                        {
                            "path": "/user/hand/right/input/thumbstick",
                            "mode": "joystick",
                            "inputs": {
                                "position": {"output": "/actions/main/in/Move"}
                            }
                        }
                    ],
                    "poses": [
                        {"output": "/actions/main/in/LeftPose", "path": "/user/hand/left/pose/raw"}
                    ],
                    "haptics": [
                        {"output": "/actions/main/out/Haptic", "path": "/user/hand/left/output/haptic"}
                    ]
                }
            }
        }"#,
    )?;
    let manifest_path = dir.join("actions.json");
    fs::write(
        &manifest_path,
        r#"{
            "action_sets": [{"name": "/actions/main", "usage": "leftright"}],
            "actions": [
                {"name": "/actions/main/in/Fire", "type": "boolean"},
                {"name": "/actions/main/in/Pull", "type": "vector1"},
                {"name": "/actions/main/in/Move", "type": "vector2"},
                {"name": "/actions/main/in/LeftPose", "type": "pose"},
                {"name": "/actions/main/out/Haptic", "type": "vibration"}
            ],
            "default_bindings": [
                {"controller_type": "oculus_touch", "binding_url": "bindings_oculus_touch.json"}
            ]
        }"#,
    )?;
    Ok(manifest_path)
}

#[test]
fn real_cpp_openvr_vulkan_dmabuf_vaapi_and_live_resolution_change() {
    let dir = TempDir::new("snailxr_openvr_abi_lab").expect("create private temp dir");
    let runtime_bin = dir.path.join("runtime/bin/linux64");
    fs::create_dir_all(&runtime_bin).expect("create runtime bin dir");
    let so_src = find_or_build_vrclient_so(&dir.path.join("vrclient_target"));
    let vrclient_dst = runtime_bin.join("vrclient.so");
    std::os::unix::fs::symlink(&so_src, &vrclient_dst).expect("symlink vrclient.so");

    let manifest_path = write_test_manifest(&dir.path).expect("write test actions.json");

    let pose_sock = dir.path.join("pose_v2.sock");
    let frame_sock = dir.path.join("frame_ipc.sock");

    let stop = Arc::new(AtomicBool::new(false));
    let pose_slot = Arc::new(LatestPoseInputSlot::default());

    let head_sample = PoseSample {
        pose: Pose {
            orientation: [0.0, 0.0, 0.0, 1.0],
            position: [0.25, 1.65, -0.4],
            linear_velocity: [0.0; 3],
            angular_velocity: [0.0; 3],
        },
        validity: PoseValidity {
            position: PoseComponentState::Tracked,
            orientation: PoseComponentState::Tracked,
            linear_velocity_valid: false,
            angular_velocity_valid: false,
        },
        predicted: false,
    };
    let pc_now = TimestampNs::new(ClockDomain::Pc, 1_000_000_000);
    pose_slot
        .try_publish_head(PoseUpdate {
            source: PoseSource::QuestM6,
            source_space_id: 1,
            session_id: SessionId::new(11),
            sequence: 1,
            reference_space_generation: ReferenceSpaceGeneration::INITIAL,
            clock_mapping_revision: 1,
            spatial_transform_revision: 1,
            observed_at_headset: TimestampNs::new(ClockDomain::Headset, 1_000_000_000),
            pose_time_headset: TimestampNs::new(ClockDomain::Headset, 1_010_000_000),
            target_display_time_headset: TimestampNs::new(ClockDomain::Headset, 1_020_000_000),
            received_at_pc: pc_now,
            observed_at_pc: pc_now,
            pose_time_pc: pc_now,
            target_display_time_pc: TimestampNs::new(ClockDomain::Pc, 1_020_000_000),
            mapping_uncertainty: DurationNs::new(1_000_000),
            head: head_sample,
        })
        .expect("publish initial head pose");
    let ctrl_sample = PoseSample {
        pose: Pose {
            position: [-0.2, 1.2, -0.35],
            ..head_sample.pose
        },
        ..head_sample
    };
    pose_slot
        .try_publish_controllers(
            TouchPlusControllerState {
                connected: true,
                sample: ctrl_sample,
                trigger: 0.85,
                grip: 0.1,
                thumbstick: [0.0, 0.0],
                buttons_pressed: touch_plus_buttons::TRIGGER_CLICK,
                buttons_touched: touch_plus_buttons::TRIGGER_CLICK,
            },
            TouchPlusControllerState {
                connected: true,
                sample: ctrl_sample,
                trigger: 0.0,
                grip: 0.0,
                thumbstick: [0.45, -0.65],
                buttons_pressed: 0,
                buttons_touched: 0,
            },
        )
        .expect("publish Touch Plus controllers");

    // Start Canal A v2 listener
    let pose_listener = bind_v2_listener(&pose_sock).expect("bind Canal A v2 listener");
    pose_listener
        .set_nonblocking(true)
        .expect("nonblocking pose listener");
    let pose_epoch = ServerEpoch::generate().expect("generate epoch");
    let pose_slot_srv = pose_slot.clone();
    let stop_pose = stop.clone();
    let pose_thread = thread::spawn(move || {
        while !stop_pose.load(Ordering::Acquire) {
            match pose_listener.accept() {
                Ok((stream, _)) => {
                    let _ = stream.set_read_timeout(Some(Duration::from_millis(20)));
                    let _ = stream.set_write_timeout(Some(Duration::from_millis(20)));
                    let _ =
                        serve_v2_connection_until(stream, pose_epoch, &pose_slot_srv, &stop_pose);
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(2));
                }
                Err(_) => break,
            }
        }
    });

    // Start Canal B FrameIpc + Vulkan compute + VA-API host thread
    let frame_listener = FrameIpcListener::bind(&frame_sock).expect("bind FrameIpc listener");
    frame_listener
        .set_nonblocking(true)
        .expect("nonblocking frame listener");
    let stop_frame = stop.clone();
    let frame_thread = thread::spawn(
        move || -> (Vec<EncodedAccessUnit>, Vec<EncodedAccessUnit>) {
            let gpu = GpuDevice::create_external().expect("create external Vulkan device");
            // Phase 1 SBS: 2 * 640 x 360 = 1280 x 360
            let mut session =
                ZeroCopyVideoSession::open(&gpu, "/dev/dri/renderD128", 1280, 360, 90, 8_000_000)
                    .expect("open ZeroCopyVideoSession 1280x360");

            let mut phase1_units = Vec::new();
            let mut phase2_units = Vec::new();
            let mut resized = false;
            let mut pending_left: Option<(SubmitEyeMsg, Option<std::os::fd::OwnedFd>)> = None;
            let mut pending_right: Option<(SubmitEyeMsg, Option<std::os::fd::OwnedFd>)> = None;
            let mut next_frame_num = 1_u64;

            let conn = loop {
                if stop_frame.load(Ordering::Acquire) {
                    return (phase1_units, phase2_units);
                }
                match frame_listener.accept() {
                    Ok(c) => {
                        let _ = c.set_nonblocking(true);
                        break c;
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(2));
                    }
                    Err(e) => panic!("FrameIpc accept failed: {e}"),
                }
            };

            // Send initial recommended 640x360 feedback right away.
            conn.send_feedback(
                ServerFrameFeedbackMsg {
                    config_revision: 1,
                    recommended_eye_width: 640,
                    recommended_eye_height: 360,
                    active_refresh_millihz: 90_000,
                    released_image_id: 0,
                    dropped_late_frames: 0,
                    sharpness_mille: 0,
                    mip_lod_bias_mille: 0,
                    pace_divisor: 0,
                },
                false,
            )
            .expect("send initial feedback");

            let deadline = Instant::now() + Duration::from_secs(10);
            while Instant::now() < deadline {
                if stop_frame.load(Ordering::Acquire) && phase2_units.len() >= 3 {
                    break;
                }
                match conn.recv_message(true) {
                    Ok(Some(FrameClientMessage::RegisterImage { msg, dmabuf_fd })) => {
                        session
                            .register_image(&msg, dmabuf_fd)
                            .expect("register DMA-BUF image");
                    }
                    Ok(Some(FrameClientMessage::UnregisterImage(msg))) => {
                        if let Err(err) = session.unregister_image(msg.image_id) {
                            let _ = err;
                        }
                    }
                    Ok(Some(
                        FrameClientMessage::UploadRawImage { .. }
                        | FrameClientMessage::OverlayLayer(_)
                        | FrameClientMessage::CompositorVisuals(_),
                    )) => {}
                    Ok(Some(FrameClientMessage::SubmitEye {
                        msg,
                        acquire_sync_fd,
                    })) => {
                        if msg.eye == 0 {
                            pending_left = Some((msg, acquire_sync_fd));
                        } else {
                            pending_right = Some((msg, acquire_sync_fd));
                        }
                        if pending_left.is_some() && pending_right.is_some() {
                            let (l_msg, l_fd) = pending_left.take().unwrap();
                            let (r_msg, r_fd) = pending_right.take().unwrap();
                            let fid = FrameId::new(next_frame_num);
                            next_frame_num += 1;
                            let ts = TimestampNs::new(
                                ClockDomain::Pc,
                                1_000_000_000 + fid.get() * 11_111_111,
                            );
                            let au = session
                                .compose_and_encode(&l_msg, &r_msg, l_fd, r_fd, fid, ts)
                                .expect("zero-copy compose + encode");
                            if !resized {
                                phase1_units.push(au);
                                if phase1_units.len() >= 3 {
                                    // Trigger live dynamic resize to 1280x720 per eye (2560x720 SBS).
                                    session
                                        .reconfigure(2560, 720, 90, 12_000_000)
                                        .expect("reconfigure ZeroCopyVaapiSession to 2560x720");
                                    resized = true;
                                    conn.send_feedback(
                                        ServerFrameFeedbackMsg {
                                            config_revision: 2,
                                            recommended_eye_width: 1280,
                                            recommended_eye_height: 720,
                                            active_refresh_millihz: 90_000,
                                            released_image_id: r_msg.image_id,
                                            dropped_late_frames: 0,
                                            sharpness_mille: 0,
                                            mip_lod_bias_mille: 0,
                                            pace_divisor: 0,
                                        },
                                        false,
                                    )
                                    .expect("send resize feedback");
                                }
                            } else {
                                phase2_units.push(au);
                                if phase2_units.len() >= 3 {
                                    break;
                                }
                            }
                        }
                    }
                    Ok(None) => break,
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        if stop_frame.load(Ordering::Acquire) {
                            break;
                        }
                        thread::sleep(Duration::from_millis(1));
                    }
                    Err(_) => break,
                }
            }
            (phase1_units, phase2_units)
        },
    );

    // Launch real compiled C++ probe linking system libopenvr_api.so & Vulkan!
    let status = Command::new(OPENVR_ABI_PROBE_BIN)
        .arg(&manifest_path)
        .env("VR_OVERRIDE", dir.path.join("runtime"))
        .env("SNAILXR_POSE_V2_SOCKET", &pose_sock)
        .env("SNAILXR_FRAME_SOCKET", &frame_sock)
        .env("SNAILXR_EYE_WIDTH", "640")
        .env("SNAILXR_EYE_HEIGHT", "360")
        .status()
        .expect("run C++ openvr_abi_probe binary");
    if !status.success() {
        stop.store(true, Ordering::Release);
        let _ = pose_thread.join();
        let (p1, p2) = frame_thread.join().expect("frame thread panicked");
        panic!(
            "openvr_abi_probe exited with {status} (phase1={}, phase2={})",
            p1.len(),
            p2.len()
        );
    }

    // Verify HapticPulseCmd triggered from C++ IVRInput::TriggerHapticVibrationAction reached Canal A!
    let hap = pose_slot
        .try_pop_haptic()
        .expect("pop haptic")
        .expect("expected haptic command from C++ OpenVR app");
    assert_eq!(hap.controller, 0);
    assert!((hap.amplitude - 0.7).abs() < 1e-4);

    stop.store(true, Ordering::Release);
    let _ = pose_thread.join();
    let (mut phase1, mut phase2) = frame_thread.join().expect("frame thread panicked");

    assert!(
        phase1.len() >= 3,
        "expected >=3 encoded phase-1 frames (got {})",
        phase1.len()
    );
    assert!(
        phase2.len() >= 3,
        "expected >=3 encoded phase-2 frames after resize (got {})",
        phase2.len()
    );

    let au1 = phase1.pop().unwrap();
    let au2 = phase2.pop().unwrap();

    // Verify Annex-B BT.709 VUI + actual ffmpeg decode pixel-accurate roundtrip at BOTH 1280x360 and 2560x720!
    verify_avc_bt709_vui(&au1, Duration::from_secs(5)).expect("phase 1 BT.709 VUI check");
    verify_avc_bt709_vui(&au2, Duration::from_secs(5)).expect("phase 2 BT.709 VUI check");

    let solid = |w: u32, h: u32, px: [u8; 4]| -> Vec<u8> {
        let mut v = Vec::with_capacity((w * h * 4) as usize);
        for _ in 0..(w * h) {
            v.extend_from_slice(&px);
        }
        v
    };

    let ref1_l = solid(640, 360, [217, 38, 26, 255]);
    let ref1_r = solid(640, 360, [26, 64, 230, 255]);
    let ref1_nv12 = rgba_stereo_to_nv12(&ref1_l, &ref1_r, 640, 360).unwrap();
    let au1_fid = au1.frame_id;
    let au1_ts = au1.source_time;
    let max_err_1 = verify_finite_avc_decode(
        &EncoderReport {
            backend: HardwareAvcBackend::Vaapi {
                render_node: PathBuf::from("/dev/dri/renderD128"),
            },
            access_units: vec![au1],
            input_bytes: ref1_nv12.len(),
            encoded_bytes: 0,
            finite_batch_time: Duration::ZERO,
        },
        1280,
        360,
        &[EncoderFrame {
            frame_id: au1_fid,
            source_time: au1_ts,
            nv12: ref1_nv12,
        }],
        Duration::from_secs(5),
    )
    .expect("phase 1 decode");
    assert!(max_err_1 <= 8, "phase 1 pixel max_err={max_err_1} > 8");

    let ref2_l = solid(1280, 720, [38, 217, 51, 255]);
    let ref2_r = solid(1280, 720, [230, 204, 26, 255]);
    let ref2_nv12 = rgba_stereo_to_nv12(&ref2_l, &ref2_r, 1280, 720).unwrap();
    let au2_fid = au2.frame_id;
    let au2_ts = au2.source_time;
    let max_err_2 = verify_finite_avc_decode(
        &EncoderReport {
            backend: HardwareAvcBackend::Vaapi {
                render_node: PathBuf::from("/dev/dri/renderD128"),
            },
            access_units: vec![au2],
            input_bytes: ref2_nv12.len(),
            encoded_bytes: 0,
            finite_batch_time: Duration::ZERO,
        },
        2560,
        720,
        &[EncoderFrame {
            frame_id: au2_fid,
            source_time: au2_ts,
            nv12: ref2_nv12,
        }],
        Duration::from_secs(5),
    )
    .expect("phase 2 decode");
    assert!(max_err_2 <= 8, "phase 2 pixel max_err={max_err_2} > 8");
}
