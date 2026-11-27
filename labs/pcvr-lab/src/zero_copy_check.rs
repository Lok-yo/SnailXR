//! Host-only end-to-end verification of SnailXR zero-copy GPU + VA-API + dynamic resize IPC.

use std::fs::DirBuilder;
use std::net::{SocketAddr, TcpStream, UdpSocket};
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use snail_codec::{parse_annex_b_access_units, AccessUnitDependency};
use snail_core::{
    Capabilities, ClockDomain, ControllerId, DurationNs, FrameId, Pose, ReferenceSpaceGeneration,
    SessionId, TimestampNs,
};
use snail_gpu::{
    rgba_stereo_to_nv12, verify_avc_bt709_vui, verify_finite_avc_decode, EncodedAccessUnit,
    EncoderFrame, EncoderReport, ExportedDmaBufRgba, GpuDevice, HardwareAvcBackend,
    ResampleQuality, ZeroCopyVideoSession,
};
use snail_local_ipc::{
    FrameIpcClient, HapticPulseCmd, PoseCursor, PoseReplyState, PoseV2Client, SubmitEyeMsg,
};
use snail_protocol::{
    decode_message, encode_message, CapabilityFlags, ClientHello, ClockSyncComplete,
    ClockSyncRequest, CodecId, CodecSet, ControllerState, Disconnect, DisconnectReason,
    EndpointCapabilities, Envelope, Message, PoseFlags, ProtocolVersion, Sequence, StreamId,
    StreamReady, TrackedPose, TrackingPacket, ViewLayout, HEADER_LEN, MAX_CONTROL_PAYLOAD_BYTES,
    MAX_VIDEO_PACKETS_PER_FRAME, PROTOCOL_MAJOR, PROTOCOL_MINOR,
};
use snail_server::{
    DynamicStreamController, FrameHostConfig, FrameIpcHostService, LiveVideoMailbox,
    M7SyntheticServer, PoseInputIpcService, PoseInputTrackingSink, PoseSourceBinding,
    SyntheticServerConfig, VideoSourceProfile,
};
use snail_transport::{ControlReceiveOutcome, ControlSendOutcome, TcpControlStream};

const PHASES: &[(u32, u32, u32, u32, u32)] = &[
    // (eye_w, eye_h, refresh_millihz, bitrate_bps, config_revision) -> SBS 640x360, 1280x720, 960x540
    (320, 360, 90_000, 4_000_000, 1),
    (640, 720, 90_000, 8_000_000, 2),
    (480, 540, 72_000, 6_000_000, 3),
];

struct PrivateDirGuard {
    path: PathBuf,
}

impl PrivateDirGuard {
    fn create(prefix: &str) -> Result<Self, String> {
        let dir = std::env::temp_dir().join(format!(
            "{prefix}-{}-{}",
            std::process::id(),
            pc_now()?.as_nanos()
        ));
        DirBuilder::new()
            .mode(0o700)
            .create(&dir)
            .map_err(|e| format!("create private socket dir {}: {e}", dir.display()))?;
        Ok(Self { path: dir })
    }

    fn child(&self, name: &str) -> PathBuf {
        self.path.join(name)
    }
}

impl Drop for PrivateDirGuard {
    fn drop(&mut self) {
        if let Ok(entries) = std::fs::read_dir(&self.path) {
            for entry in entries.flatten() {
                let _ = std::fs::remove_file(entry.path());
            }
        }
        let _ = std::fs::remove_dir(&self.path);
    }
}

fn pc_now() -> Result<TimestampNs, String> {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: valid timespec storage and monotonic PC clock.
    if unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) } != 0 {
        return Err("clock_gettime(CLOCK_MONOTONIC) failed".into());
    }
    let nanos = u64::try_from(ts.tv_sec)
        .ok()
        .and_then(|s| s.checked_mul(1_000_000_000))
        .and_then(|ns| ns.checked_add(u64::try_from(ts.tv_nsec).ok()?))
        .ok_or("monotonic clock overflow")?;
    Ok(TimestampNs::new(ClockDomain::Pc, nanos))
}

fn headset_now() -> Result<TimestampNs, String> {
    let pc = pc_now()?;
    Ok(TimestampNs::new(
        ClockDomain::Headset,
        pc.as_nanos().saturating_add(7_500_000),
    ))
}

fn solid_rgba_pattern(w: u32, h: u32, left_eye: bool, seed: u8) -> Vec<u8> {
    let mut rgba = Vec::with_capacity((w * h * 4) as usize);
    let top_color = if left_eye {
        [
            210u8.saturating_sub(seed * 10),
            48u8.saturating_add(seed * 12),
            28,
            255,
        ]
    } else {
        [
            28,
            120u8.saturating_add(seed * 10),
            210u8.saturating_sub(seed * 10),
            255,
        ]
    };
    let bot_color = if left_eye {
        [
            45,
            175u8.saturating_sub(seed * 10),
            70u8.saturating_add(seed * 12),
            255,
        ]
    } else {
        [
            185u8.saturating_sub(seed * 10),
            75u8.saturating_add(seed * 10),
            150,
            255,
        ]
    };
    for y in 0..h {
        let px = if y < h / 2 { top_color } else { bot_color };
        for _ in 0..w {
            rgba.extend_from_slice(&px);
        }
    }
    rgba
}

fn verify_decoded_sbs_units(
    render_node: &Path,
    eye_w: u32,
    eye_h: u32,
    left_rgba: &[u8],
    right_rgba: &[u8],
    units: Vec<EncodedAccessUnit>,
) -> Result<u8, String> {
    let sbs_w = eye_w * 2;
    for unit in &units {
        verify_avc_bt709_vui(unit, Duration::from_secs(5))?;
    }
    let ref_nv12 = rgba_stereo_to_nv12(left_rgba, right_rgba, eye_w, eye_h)
        .map_err(|e| format!("rgba_stereo_to_nv12: {e}"))?;
    let originals = units
        .iter()
        .map(|u| EncoderFrame {
            frame_id: u.frame_id,
            source_time: u.source_time,
            nv12: ref_nv12.clone(),
        })
        .collect::<Vec<_>>();
    let max_err = verify_finite_avc_decode(
        &EncoderReport {
            backend: HardwareAvcBackend::Vaapi {
                render_node: render_node.to_path_buf(),
            },
            access_units: units,
            input_bytes: ref_nv12.len() * originals.len(),
            encoded_bytes: 0,
            finite_batch_time: Duration::ZERO,
        },
        sbs_w,
        eye_h,
        &originals,
        Duration::from_secs(5),
    )?;
    if max_err > 12 {
        return Err(format!(
            "decoded SBS {sbs_w}x{eye_h} BT.709 NV12 roundtrip max_err={max_err} > 12"
        ));
    }
    Ok(max_err)
}

fn stage_a_direct_zero_copy(render_node: &Path) -> Result<(usize, u8), String> {
    let gpu =
        GpuDevice::create_external().map_err(|e| format!("GpuDevice::create_external: {e}"))?;
    let (init_w, init_h, init_hz, init_bps, _) = PHASES[0];
    let mut session = ZeroCopyVideoSession::open(
        &gpu,
        render_node,
        init_w * 2,
        init_h,
        init_hz / 1000,
        init_bps,
    )?;

    let mut frame_seq = 1u64;
    let mut max_bt709_err = 0u8;
    let mut total_units = 0usize;

    for (idx, &(eye_w, eye_h, refresh_mhz, bitrate_bps, _rev)) in PHASES.iter().enumerate() {
        let sbs_w = eye_w * 2;
        if idx > 0 {
            session.reconfigure(sbs_w, eye_h, refresh_mhz / 1000, bitrate_bps)?;
        }

        let left_id = (idx as u64) * 2 + 1;
        let right_id = (idx as u64) * 2 + 2;
        let left_rgba = solid_rgba_pattern(eye_w, eye_h, true, idx as u8 + 1);
        let right_rgba = solid_rgba_pattern(eye_w, eye_h, false, idx as u8 + 3);
        let left_img = ExportedDmaBufRgba::create_and_upload(&gpu, eye_w, eye_h, &left_rgba)
            .map_err(|e| format!("create left DMA-BUF: {e}"))?;
        let right_img = ExportedDmaBufRgba::create_and_upload(&gpu, eye_w, eye_h, &right_rgba)
            .map_err(|e| format!("create right DMA-BUF: {e}"))?;
        let (left_reg, left_fd) = left_img
            .export_dmabuf(left_id)
            .map_err(|e| format!("export left dmabuf: {e}"))?;
        let (right_reg, right_fd) = right_img
            .export_dmabuf(right_id)
            .map_err(|e| format!("export right dmabuf: {e}"))?;

        session
            .register_image(&left_reg, left_fd)
            .map_err(|e| format!("register left image: {e}"))?;
        session
            .register_image(&right_reg, right_fd)
            .map_err(|e| format!("register right image: {e}"))?;

        let expected_registered = (idx + 1) * 2;
        if session.registered_images() != expected_registered {
            return Err(format!(
                "expected {expected_registered} registered images across resize, got {}",
                session.registered_images()
            ));
        }

        let mut phase_units = Vec::with_capacity(2);
        for _ in 0..2 {
            let fid = FrameId::new(frame_seq);
            frame_seq += 1;
            let now = pc_now()?;
            let submitted_at_pc_ns = i64::try_from(now.as_nanos()).map_err(|_| "pc ns overflow")?;
            let left_submit = SubmitEyeMsg {
                frame_id: fid.get(),
                eye: 0,
                image_id: left_id,
                uv_bounds: [0.0, 0.0, 1.0, 1.0],
                pose_sequence: fid.get() as u32,
                submitted_at_pc_ns,
                has_acquire_sync_fd: false,
                render_work_ns: 0,
                deadline_missed: false,
            };
            let right_submit = SubmitEyeMsg {
                frame_id: fid.get(),
                eye: 1,
                image_id: right_id,
                uv_bounds: [0.0, 0.0, 1.0, 1.0],
                pose_sequence: fid.get() as u32,
                submitted_at_pc_ns,
                has_acquire_sync_fd: false,
                render_work_ns: 0,
                deadline_missed: false,
            };
            let unit =
                session.compose_and_encode(&left_submit, &right_submit, None, None, fid, now)?;
            phase_units.push(unit);
            total_units += 1;
        }
        let err = verify_decoded_sbs_units(
            render_node,
            eye_w,
            eye_h,
            &left_rgba,
            &right_rgba,
            phase_units,
        )?;
        max_bt709_err = max_bt709_err.max(err);
    }
    Ok((total_units, max_bt709_err))
}

fn protocol_version() -> ProtocolVersion {
    ProtocolVersion::new(PROTOCOL_MAJOR, PROTOCOL_MINOR)
}

fn send_tcp(
    stream: &mut TcpControlStream,
    session: SessionId,
    msg: Message<'_>,
) -> Result<(), String> {
    let mut payload = [0u8; HEADER_LEN + MAX_CONTROL_PAYLOAD_BYTES];
    let n = encode_message(
        &Envelope {
            version: protocol_version(),
            session_id: session,
            message: msg,
        },
        &mut payload,
    )
    .map_err(|e| format!("encode TCP msg: {e}"))?;
    let mut outcome = stream.try_send(&payload[..n]).map_err(|e| e.to_string())?;
    let deadline = Instant::now() + Duration::from_secs(2);
    while outcome == ControlSendOutcome::Pending {
        if Instant::now() >= deadline {
            return Err("TCP control flush timed out".into());
        }
        std::thread::sleep(Duration::from_millis(1));
        outcome = stream.poll_flush().map_err(|e| e.to_string())?;
    }
    Ok(())
}

fn send_udp(
    udp: &UdpSocket,
    peer: SocketAddr,
    session: SessionId,
    msg: Message<'_>,
) -> Result<(), String> {
    let mut payload = [0u8; 1200];
    let n = encode_message(
        &Envelope {
            version: protocol_version(),
            session_id: session,
            message: msg,
        },
        &mut payload,
    )
    .map_err(|e| format!("encode UDP msg: {e}"))?;
    udp.send_to(&payload[..n], peer)
        .map_err(|e| e.to_string())?;
    Ok(())
}

struct FrameAssembly {
    config_revision: u32,
    frame_id: FrameId,
    source_time: TimestampNs,
    bytes: Vec<u8>,
    received_fragments: Vec<bool>,
    received_count: usize,
}

fn controller_wire(id: ControllerId, trigger: f32, stick: [f32; 2]) -> ControllerState {
    let tracked_flags = PoseFlags::POSITION_VALID
        .union(PoseFlags::ORIENTATION_VALID)
        .union(PoseFlags::POSITION_TRACKED)
        .union(PoseFlags::ORIENTATION_TRACKED)
        .union(PoseFlags::TRACKED);
    ControllerState {
        controller_id: id,
        tracked_pose: TrackedPose {
            pose: Pose::IDENTITY,
            flags: tracked_flags,
        },
        buttons: if id == ControllerId::LEFT { 1 } else { 2 },
        trigger,
        grip: 0.1,
        thumbstick: stick,
    }
}

fn stage_b_server_dynamic_loopback(render_node: &Path) -> Result<(u64, u32, usize), String> {
    let dir = PrivateDirGuard::create("snailxr-zerocopy-loopback")?;
    let pose_socket = dir.child("pose-v2.sock");
    let frame_socket = dir.child("frame.sock");
    let control_addr: SocketAddr = "127.0.0.1:0"
        .parse()
        .map_err(|e: std::net::AddrParseError| e.to_string())?;
    let realtime_addr: SocketAddr = "127.0.0.1:0"
        .parse()
        .map_err(|e: std::net::AddrParseError| e.to_string())?;

    let pose_service =
        PoseInputIpcService::bind(&pose_socket).map_err(|e| format!("pose bind: {e}"))?;
    let pose_slot = pose_service.slot();
    let mailbox = LiveVideoMailbox::default();
    if !mailbox.activate_spatial_revision(1) {
        return Err("failed to activate initial spatial revision 1".into());
    }
    let (w0, h0, hz0, bps0, _) = PHASES[0];
    let controller = DynamicStreamController::new(SessionId::new(1), w0, h0, hz0, bps0)
        .map_err(|e| format!("DynamicStreamController::new: {e}"))?;

    let binding = PoseSourceBinding {
        source_space_id: 1,
        generation: ReferenceSpaceGeneration::INITIAL,
        spatial_transform_revision: 1,
    };
    let mut sink = PoseInputTrackingSink::new(Arc::clone(&pose_slot), binding);

    let frame_host = FrameIpcHostService::start(
        FrameHostConfig {
            frame_socket: frame_socket.clone(),
            render_node: render_node.to_path_buf(),
            initial_eye_width: w0,
            initial_eye_height: h0,
            refresh_millihz: hz0,
            bitrate_bps: bps0,
            codec: CodecId::AVC,
            min_send_lead_ms: 8,
            standalone_preconfirmed: false,
            auto_drs: false,
            resample_quality: ResampleQuality::Lanczos2Cas,
            auto_drs_min_scale_mille: 500,
            auto_drs_max_scale_mille: 1_000,
            desktop: None,
            streamers: None,
        },
        Arc::clone(&pose_slot),
        mailbox.clone(),
        Arc::clone(&controller),
    )
    .map_err(|e| format!("FrameIpcHostService::start: {e}"))?;

    let mut srv_cfg =
        SyntheticServerConfig::m7(control_addr, realtime_addr, Duration::from_secs(4), 800);
    srv_cfg.source = VideoSourceProfile::PcvrAvcSbs;
    let server =
        M7SyntheticServer::bind(srv_cfg).map_err(|e| format!("M7SyntheticServer::bind: {e}"))?;
    let endpoints = server.endpoints();
    let mailbox_srv = mailbox.clone();
    let controller_srv = Arc::clone(&controller);
    let server_handle = std::thread::spawn(move || {
        server
            .run_with_dynamic_pcvr(&mut sink, mailbox_srv, controller_srv)
            .map_err(|e| format!("M7SyntheticServer: {e}"))
    });

    // Target phase index (0..2).
    let active_phase = Arc::new(AtomicU8::new(0));
    let done = Arc::new(AtomicBool::new(false));
    let haptic_sent = Arc::new(AtomicBool::new(false));
    let gpu = GpuDevice::create_external().map_err(|e| format!("client GpuDevice: {e}"))?;

    // Connect simulated Quest TCP + UDP client.
    let started = Instant::now();
    let tcp_stream = loop {
        match TcpStream::connect(endpoints.control) {
            Ok(s) => break s,
            Err(e) => {
                if server_handle.is_finished() {
                    let res = server_handle.join().map_err(|_| {
                        "M7SyntheticServer panicked before client connect".to_string()
                    })?;
                    return Err(format!(
                        "M7SyntheticServer exited before client connect to {}: {res:?}",
                        endpoints.control
                    ));
                }
                if started.elapsed() > Duration::from_secs(3) {
                    return Err(format!(
                        "timed out connecting to synthetic control port {} (err: {e})",
                        endpoints.control
                    ));
                }
            }
        }
        std::thread::sleep(Duration::from_millis(5));
    };
    let mut tcp = TcpControlStream::from_stream(tcp_stream, HEADER_LEN + MAX_CONTROL_PAYLOAD_BYTES)
        .map_err(|e| e.to_string())?;
    let caps = EndpointCapabilities {
        limits: Capabilities::new(2560, 720, 90_000, 30_000_000).map_err(|e| e.to_string())?,
        codecs: CodecSet::EMPTY.with(CodecId::AVC),
        features: CapabilityFlags::HEAD_POSE
            .union(CapabilityFlags::PRIMARY_CONTROLLER_POSE)
            .union(CapabilityFlags::CONTROLLER_INPUT_SNAPSHOT),
    };
    send_tcp(
        &mut tcp,
        SessionId::new(0),
        Message::ClientHello(ClientHello {
            sequence: Sequence::new(0),
            version: protocol_version(),
            client_name: "SIMULATED-QUEST-ZERO-COPY",
            capabilities: caps,
        }),
    )?;

    let mut session_id = SessionId::new(0);
    let mut tcp_seq = 1u32;
    let mut current_stream_id: Option<StreamId> = None;
    let mut current_revision = 0u32;
    let wait_start = Instant::now();
    while current_stream_id.is_none() {
        if wait_start.elapsed() > Duration::from_secs(4) {
            return Err("timed out waiting for ServerHello / initial StreamStart".into());
        }
        match tcp.try_receive().map_err(|e| e.to_string())? {
            ControlReceiveOutcome::Frame(bytes) => {
                let env = decode_message(bytes).map_err(|e| e.to_string())?;
                match env.message {
                    Message::ServerHello(hello) => {
                        session_id = hello.session_id;
                    }
                    Message::StreamStart(start) => {
                        if session_id.get() == 0 {
                            return Err("received StreamStart before ServerHello".into());
                        }
                        if start.configuration.view_layout != ViewLayout::StereoSideBySide
                            || start.configuration.codec != CodecId::AVC
                            || start.configuration.stream.width_pixels() != w0 * 2
                            || start.configuration.stream.height_pixels() != h0
                            || start.config_revision != 1
                        {
                            return Err(format!("unexpected initial StreamStart: {start:?}"));
                        }
                        send_tcp(
                            &mut tcp,
                            session_id,
                            Message::StreamReady(StreamReady {
                                sequence: Sequence::new(tcp_seq),
                                stream_id: start.stream_id,
                                config_revision: start.config_revision,
                            }),
                        )?;
                        tcp_seq += 1;
                        current_stream_id = Some(start.stream_id);
                        current_revision = start.config_revision;
                    }
                    other => return Err(format!("unexpected handshake message: {other:?}")),
                }
            }
            ControlReceiveOutcome::WouldBlock => std::thread::sleep(Duration::from_millis(2)),
        }
    }

    // Spawn local VR runtime client thread (Canal A v2 Pose/Haptics + Canal B FrameIpc DMA-BUF).
    let done_vr = Arc::clone(&done);
    let haptic_sent_vr = Arc::clone(&haptic_sent);
    let frame_socket_vr = frame_socket.clone();
    let pose_socket_vr = pose_socket.clone();
    let vr_handle = std::thread::spawn(move || -> Result<(u32, u32), String> {
        let mut pose_client =
            PoseV2Client::connect_timeout(&pose_socket_vr, Duration::from_secs(2))
                .map_err(|e| format!("PoseV2Client connect: {e}"))?;
        let frame_client =
            FrameIpcClient::connect_timeout(&frame_socket_vr, Duration::from_secs(2))
                .map_err(|e| format!("FrameIpcClient connect: {e}"))?;
        frame_client
            .set_nonblocking(true)
            .map_err(|e| format!("FrameIpcClient set_nonblocking: {e}"))?;

        let mut cursor = PoseCursor::EMPTY;
        let mut valid_head_pose = None;
        let pose_deadline = Instant::now() + Duration::from_secs(4);
        while Instant::now() < pose_deadline {
            let reply = pose_client
                .request_latest_timeout(cursor, Duration::from_millis(200))
                .map_err(|e| format!("PoseV2 request_latest: {e}"))?;
            cursor = cursor.after(reply.head);
            if matches!(
                reply.head.state,
                PoseReplyState::Updated(_) | PoseReplyState::Unchanged(_)
            ) && reply.left.connected
                && reply.right.connected
            {
                valid_head_pose = Some(reply);
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let _first_pose = valid_head_pose
            .ok_or("timed out waiting for valid calibrated head + controller poses")?;

        // Verify Canal A v2 haptic upstream queue works end-to-end.
        let haptic_cmd = HapticPulseCmd {
            controller: 1,
            start_offset_s: 0.0,
            duration_s: 0.015,
            frequency_hz: 160.0,
            amplitude: 0.75,
        };
        pose_client
            .send_haptic_timeout(cursor, haptic_cmd, Duration::from_millis(200))
            .map_err(|e| format!("send_haptic_timeout: {e}"))?;
        haptic_sent_vr.store(true, Ordering::Release);

        // Pre-allocate and register DMA-BUF eye image pairs for all 3 resolutions once.
        let mut eye_images: Vec<(ExportedDmaBufRgba, ExportedDmaBufRgba, u64, u64)> =
            Vec::with_capacity(PHASES.len());
        for (idx, &(ew, eh, _, _, _)) in PHASES.iter().enumerate() {
            let lid = (idx as u64) * 2 + 10;
            let rid = (idx as u64) * 2 + 11;
            let l_img = ExportedDmaBufRgba::create_and_upload(
                &gpu,
                ew,
                eh,
                &solid_rgba_pattern(ew, eh, true, idx as u8 + 5),
            )
            .map_err(|e| format!("alloc L DMA-BUF {ew}x{eh}: {e}"))?;
            let r_img = ExportedDmaBufRgba::create_and_upload(
                &gpu,
                ew,
                eh,
                &solid_rgba_pattern(ew, eh, false, idx as u8 + 7),
            )
            .map_err(|e| format!("alloc R DMA-BUF {ew}x{eh}: {e}"))?;
            let (l_msg, l_fd) = l_img.export_dmabuf(lid).map_err(|e| e.to_string())?;
            let (r_msg, r_fd) = r_img.export_dmabuf(rid).map_err(|e| e.to_string())?;
            frame_client
                .register_image(l_msg, &l_fd, false)
                .map_err(|e| format!("register left {lid}: {e}"))?;
            frame_client
                .register_image(r_msg, &r_fd, false)
                .map_err(|e| format!("register right {rid}: {e}"))?;
            eye_images.push((l_img, r_img, lid, rid));
        }

        let mut latest_feedback_rev = 1u32;
        let mut feedback_count = 0u32;
        let mut fid = 1u64;
        let mut latest_pose_seq = match _first_pose.head.state {
            PoseReplyState::Updated(u) | PoseReplyState::Unchanged(u) => u.sequence,
            _ => 0,
        };
        while !done_vr.load(Ordering::Acquire) {
            while let Some(fb) = frame_client
                .try_recv_feedback()
                .map_err(|e| format!("try_recv_feedback: {e}"))?
            {
                feedback_count += 1;
                latest_feedback_rev = fb.config_revision;
                let expected = PHASES.get((fb.config_revision.saturating_sub(1)) as usize);
                if let Some(&(ew, eh, hz, _, _)) = expected {
                    if fb.recommended_eye_width != ew
                        || fb.recommended_eye_height != eh
                        || fb.active_refresh_millihz != hz
                    {
                        return Err(format!(
                            "ServerFrameFeedbackMsg mismatch for rev {}: got {}x{} @ {} mHz, expected {}x{} @ {} mHz",
                            fb.config_revision,
                            fb.recommended_eye_width,
                            fb.recommended_eye_height,
                            fb.active_refresh_millihz,
                            ew,
                            eh,
                            hz
                        ));
                    }
                }
            }

            let reply = pose_client
                .request_latest_timeout(cursor, Duration::from_millis(100))
                .map_err(|e| format!("PoseV2 poll: {e}"))?;
            cursor = cursor.after(reply.head);
            if let PoseReplyState::Updated(u) | PoseReplyState::Unchanged(u) = reply.head.state {
                latest_pose_seq = u.sequence;
            }

            let phase_idx = latest_feedback_rev
                .saturating_sub(1)
                .min((PHASES.len() - 1) as u32) as usize;
            let (_, _, left_id, right_id) = &eye_images[phase_idx];
            let now = pc_now()?;
            let submitted_at_pc_ns = i64::try_from(now.as_nanos()).map_err(|_| "pc ns overflow")?;

            frame_client
                .submit_eye(
                    SubmitEyeMsg {
                        frame_id: fid,
                        eye: 0,
                        image_id: *left_id,
                        uv_bounds: [0.0, 0.0, 1.0, 1.0],
                        pose_sequence: latest_pose_seq,
                        submitted_at_pc_ns,
                        has_acquire_sync_fd: false,
                        render_work_ns: 0,
                        deadline_missed: false,
                    },
                    None,
                    false,
                )
                .map_err(|e| format!("submit left eye: {e}"))?;
            frame_client
                .submit_eye(
                    SubmitEyeMsg {
                        frame_id: fid,
                        eye: 1,
                        image_id: *right_id,
                        uv_bounds: [0.0, 0.0, 1.0, 1.0],
                        pose_sequence: latest_pose_seq,
                        submitted_at_pc_ns,
                        has_acquire_sync_fd: false,
                        render_work_ns: 0,
                        deadline_missed: false,
                    },
                    None,
                    false,
                )
                .map_err(|e| format!("submit right eye: {e}"))?;
            fid += 1;
            std::thread::sleep(Duration::from_millis(11));
        }
        drop(eye_images);
        Ok((latest_feedback_rev, feedback_count))
    });

    // Quest UDP + live reconfigure coordinator loop.
    let udp = UdpSocket::bind("127.0.0.1:0").map_err(|e| e.to_string())?;
    udp.set_nonblocking(true).map_err(|e| e.to_string())?;
    let mut seq = 0u32;
    let mut sync_seq = 0u32;
    let mut last_sync = Instant::now() - Duration::from_secs(1);
    let mut last_tracking = Instant::now() - Duration::from_millis(10);
    let mut phase_units: [Vec<EncodedAccessUnit>; 3] = [Vec::new(), Vec::new(), Vec::new()];
    let mut phase_frame_counts = [0usize; 3];
    let mut reconfigured_to = [false; 3];
    reconfigured_to[0] = true;
    let mut assembly: Option<FrameAssembly> = None;
    let mut haptic_verified = false;
    let mut loop_broken = false;
    let loop_deadline = Instant::now() + Duration::from_secs(12);

    while !loop_broken && Instant::now() < loop_deadline {
        if haptic_sent.load(Ordering::Acquire) && !haptic_verified {
            if let Some(cmd) = pose_service.try_pop_haptic().map_err(|e| e.to_string())? {
                if (cmd.amplitude - 0.75).abs() > 0.01 || cmd.controller != 1 {
                    return Err(format!("unexpected popped haptic cmd: {cmd:?}"));
                }
                haptic_verified = true;
            }
        }

        // Pump TCP for new StreamStart announcements after live reconfigure.
        while let ControlReceiveOutcome::Frame(bytes) =
            tcp.try_receive().map_err(|e| e.to_string())?
        {
            let env = decode_message(bytes).map_err(|e| e.to_string())?;
            if env.session_id != session_id {
                return Err("SessionId changed unexpectedly during live resize".into());
            }
            match env.message {
                Message::StreamStart(start) => {
                    let idx = active_phase.load(Ordering::Acquire) as usize;
                    let (ew, eh, hz, _, exp_rev) = PHASES[idx];
                    if start.config_revision != exp_rev
                        || current_stream_id.is_some_and(|prev| start.stream_id.get() <= prev.get())
                        || start.configuration.stream.width_pixels() != ew * 2
                        || start.configuration.stream.height_pixels() != eh
                        || start.configuration.stream.refresh_rate_millihz() != hz
                    {
                        return Err(format!(
                            "StreamStart config mismatch for phase {idx} (prev={current_stream_id:?}): {start:?}"
                        ));
                    }
                    send_tcp(
                        &mut tcp,
                        session_id,
                        Message::StreamReady(StreamReady {
                            sequence: Sequence::new(tcp_seq),
                            stream_id: start.stream_id,
                            config_revision: start.config_revision,
                        }),
                    )?;
                    tcp_seq += 1;
                    current_stream_id = Some(start.stream_id);
                    current_revision = start.config_revision;
                    assembly = None;
                }
                Message::StreamStop(_) => {}
                Message::Disconnect(_) => {
                    loop_broken = true;
                    break;
                }
                other => return Err(format!("unexpected mid-stream TCP message: {other:?}")),
            }
        }

        if last_sync.elapsed() >= Duration::from_millis(40) {
            sync_seq = sync_seq.wrapping_add(1);
            send_udp(
                &udp,
                endpoints.realtime,
                session_id,
                Message::ClockSyncRequest(ClockSyncRequest {
                    sequence: Sequence::new(sync_seq),
                    t1: headset_now()?,
                }),
            )?;
            last_sync = Instant::now();
        }

        if last_tracking.elapsed() >= Duration::from_millis(4) {
            let observed = headset_now()?;
            let target = observed
                .checked_add(DurationNs::new(25_000_000))
                .ok_or("target display overflow")?;
            seq = seq.wrapping_add(1);
            let mut pose = Pose::IDENTITY;
            pose.position[0] = ((seq % 64) as f32) * 0.001;
            let tracked_flags = PoseFlags::POSITION_VALID
                .union(PoseFlags::ORIENTATION_VALID)
                .union(PoseFlags::POSITION_TRACKED)
                .union(PoseFlags::ORIENTATION_TRACKED)
                .union(PoseFlags::TRACKED);
            let ctrl_l = controller_wire(ControllerId::LEFT, 0.25, [0.1, -0.2]);
            let ctrl_r = controller_wire(ControllerId::RIGHT, 0.5, [-0.3, 0.4]);
            send_udp(
                &udp,
                endpoints.realtime,
                session_id,
                Message::Tracking(TrackingPacket {
                    sequence: Sequence::new(seq),
                    observed_time: observed,
                    pose_time: target,
                    target_display_time: target,
                    reference_space_generation: Some(1),
                    head: TrackedPose {
                        pose,
                        flags: tracked_flags,
                    },
                    controllers: [Some(ctrl_l), Some(ctrl_r)],
                }),
            )?;
            last_tracking = Instant::now();
        }

        for _ in 0..64 {
            let mut buf = [0u8; 1200];
            let (count, _) = match udp.recv_from(&mut buf) {
                Ok(v) => v,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(e) => return Err(e.to_string()),
            };
            let env = decode_message(&buf[..count]).map_err(|e| e.to_string())?;
            if env.session_id != session_id {
                return Err("UDP SessionId changed during session".into());
            }
            match env.message {
                Message::ClockSyncResponse(resp) => {
                    if resp.sequence.get() == sync_seq {
                        send_udp(
                            &udp,
                            endpoints.realtime,
                            session_id,
                            Message::ClockSyncComplete(ClockSyncComplete {
                                sequence: resp.sequence,
                                t1: resp.t1,
                                t2: resp.t2,
                                t3: resp.t3,
                                t4: headset_now()?,
                            }),
                        )?;
                    }
                }
                Message::Video(packet) => {
                    let meta = packet.metadata;
                    let phase_idx = active_phase.load(Ordering::Acquire) as usize;
                    if meta.config_revision != current_revision
                        || meta.config_revision != PHASES[phase_idx].4
                    {
                        // Discard stale fragments from preceding resolution revision cleanly.
                        continue;
                    }
                    if assembly
                        .as_ref()
                        .is_none_or(|a| a.frame_id != meta.frame_id)
                    {
                        if packet.encoded_frame_len == 0
                            || packet.encoded_frame_len > 1_024 * 1_024
                            || packet.packet_count == 0
                            || packet.packet_count > MAX_VIDEO_PACKETS_PER_FRAME
                        {
                            return Err("unbounded video AU in zero-copy loopback".into());
                        }
                        assembly = Some(FrameAssembly {
                            config_revision: meta.config_revision,
                            frame_id: meta.frame_id,
                            source_time: meta.source_time,
                            bytes: vec![0; packet.encoded_frame_len as usize],
                            received_fragments: vec![false; packet.packet_count as usize],
                            received_count: 0,
                        });
                    }
                    let a = assembly.as_mut().ok_or("missing FrameAssembly")?;
                    let i = packet.packet_index as usize;
                    if a.config_revision != meta.config_revision
                        || i >= a.received_fragments.len()
                        || a.received_fragments[i]
                    {
                        continue;
                    }
                    let start = packet.fragment_offset as usize;
                    let end = start + packet.payload.len();
                    if end > a.bytes.len() {
                        return Err("fragment beyond encoded_frame_len".into());
                    }
                    a.bytes[start..end].copy_from_slice(packet.payload);
                    a.received_fragments[i] = true;
                    a.received_count += 1;
                    if a.received_count == a.received_fragments.len() {
                        let a = assembly.take().ok_or("FrameAssembly vanished")?;
                        let table = parse_annex_b_access_units::<1>(&a.bytes)
                            .map_err(|e| format!("parse Annex B AU: {e}"))?;
                        if table.len() != 1 {
                            return Err("network AU not single access unit".into());
                        }
                        phase_frame_counts[phase_idx] += 1;
                        if phase_units[phase_idx].len() < 2 {
                            phase_units[phase_idx].push(EncodedAccessUnit {
                                frame_id: a.frame_id,
                                source_time: a.source_time,
                                dependency: AccessUnitDependency::Independent,
                                bytes: a.bytes,
                            });
                        }
                    }
                }
                _ => {}
            }
        }

        let cur = active_phase.load(Ordering::Acquire) as usize;
        if phase_frame_counts[cur] >= 3 {
            if cur + 1 < PHASES.len() {
                let next = cur + 1;
                if !reconfigured_to[next] {
                    let (nw, nh, nhz, nbps, _) = PHASES[next];
                    active_phase.store(next as u8, Ordering::Release);
                    frame_host.reconfigure(nw, nh, nhz, nbps)?;
                    reconfigured_to[next] = true;
                }
            } else if haptic_verified {
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(1));
    }

    done.store(true, Ordering::Release);
    if !loop_broken {
        let _ = send_tcp(
            &mut tcp,
            session_id,
            Message::Disconnect(Disconnect {
                sequence: Sequence::new(tcp_seq),
                reason: DisconnectReason::Requested,
            }),
        );
    }

    let (latest_fb_rev, fb_count) = vr_handle
        .join()
        .map_err(|_| "VR client thread panicked".to_string())??;
    let host_report = frame_host
        .shutdown()
        .map_err(|e| format!("frame_host.shutdown: {e}"))?;
    let _pose_report = pose_service.shutdown().map_err(|e| e.to_string())?;
    let server_report = server_handle
        .join()
        .map_err(|_| "M7SyntheticServer thread panicked".to_string())??;

    for (idx, &(ew, eh, _, _, rev)) in PHASES.iter().enumerate() {
        if phase_frame_counts[idx] < 3 || phase_units[idx].is_empty() {
            return Err(format!(
                "phase {idx} (rev {rev} {ew}x{eh}) only delivered {} frames; haptic={haptic_verified} fb_rev={latest_fb_rev} fb_count={fb_count} mailbox={:?} confirmed={:?} active={:?} host={host_report:?} srv={server_report:?}",
                phase_frame_counts[idx],
                mailbox.report(),
                controller.confirmed_stream(),
                controller.active_config(),
            ));
        }
        let units = std::mem::take(&mut phase_units[idx]);
        let ref_l = solid_rgba_pattern(ew, eh, true, idx as u8 + 5);
        let ref_r = solid_rgba_pattern(ew, eh, false, idx as u8 + 7);
        verify_decoded_sbs_units(render_node, ew, eh, &ref_l, &ref_r, units)?;
    }

    if !haptic_verified
        || latest_fb_rev != 3
        || fb_count < 3
        || host_report.dropped_admission != 0
        || host_report.encode_errors != 0
    {
        return Err(format!(
            "loopback checks incomplete: haptic_verified={haptic_verified} latest_fb_rev={latest_fb_rev} fb_count={fb_count} host={host_report:?}"
        ));
    }
    let total_sent: usize = phase_frame_counts.iter().sum();
    Ok((host_report.encoded_frames, latest_fb_rev, total_sent))
}

pub fn run(render_node: PathBuf) -> Result<(), String> {
    if !render_node.exists() {
        return Err(format!(
            "VA-API render node does not exist: {}",
            render_node.display()
        ));
    }
    let (direct_units, direct_max_bt709_err) = stage_a_direct_zero_copy(&render_node)?;
    let (host_encoded, final_rev, udp_frames) = stage_b_server_dynamic_loopback(&render_node)?;
    println!(
        "ZERO_COPY_CHECK passed render_node={} direct_units={direct_units} direct_max_bt709_err={direct_max_bt709_err} host_encoded_frames={host_encoded} final_config_revision={final_rev} udp_reassembled_frames={udp_frames} phases=640x360@90Hz->1280x720@90Hz->960x540@72Hz haptics_v2=ok bt709_vui=ok",
        render_node.display()
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zero_copy_check_passes_when_vaapi_render_node_is_present() {
        let node = PathBuf::from("/dev/dri/renderD128");
        if !node.exists() {
            return;
        }
        run(node).expect("zero-copy end-to-end check must pass on /dev/dri/renderD128");
    }
}
