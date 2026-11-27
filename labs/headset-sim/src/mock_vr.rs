//! Headless Linux VR app mock connecting to `snail-server` `pose.sock` and `frame.sock`.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use snail_local_ipc::{
    create_raw_rgba_memfd, FrameIpcClient, HapticPulseCmd, OverlayLayerMsg, PoseCursor,
    PoseReplyState, PoseV2Client, ServerFrameFeedbackMsg, SubmitEyeMsg, SystemMonotonicClock,
    UploadRawImageMsg, OVERLAY_TRANSFORM_HEAD_RELATIVE,
};

/// Configuration for `headset-sim mock-vr`.
#[derive(Clone, Debug)]
pub struct MockVrConfig {
    /// Directory containing `pose.sock` and `frame.sock`. Auto-detected when `None`.
    pub ipc_dir: Option<PathBuf>,
    /// Eye texture width (per eye).
    pub width: u32,
    /// Eye texture height (per eye).
    pub height: u32,
    /// Submission cadence in Hz.
    pub fps: u32,
    /// Maximum run duration.
    pub duration: Duration,
    /// Enable an animated HUD overlay layer.
    pub enable_overlay: bool,
    /// Emit periodic synthetic haptic pulses on right/left controller.
    pub enable_haptics: bool,
    /// Log per-second summary to stderr.
    pub quiet: bool,
}

impl Default for MockVrConfig {
    fn default() -> Self {
        Self {
            ipc_dir: None,
            width: 1024,
            height: 1024,
            fps: 90,
            duration: Duration::from_secs(15),
            enable_overlay: false,
            enable_haptics: false,
            quiet: false,
        }
    }
}

/// Summary report emitted by [`run_mock_vr`].
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct MockVrReport {
    pub ipc_dir: PathBuf,
    pub pose_samples_polled: u64,
    pub pose_updates_seen: u64,
    pub eyes_submitted: u64,
    pub frame_pairs_submitted: u64,
    pub feedback_received: u64,
    pub haptics_sent: u64,
    pub overlays_sent: u64,
    pub last_drs_scale_pct: Option<u32>,
}

/// Resolve default SnailXR IPC directory matching `snail-server serve`.
pub fn resolve_default_ipc_dir() -> PathBuf {
    if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
        return PathBuf::from(home).join(".local/share/snailxr/run");
    }
    if let Some(xdg) = std::env::var_os("XDG_RUNTIME_DIR").filter(|v| !v.is_empty()) {
        return PathBuf::from(xdg).join("snailxr");
    }
    PathBuf::from("/tmp/snailxr")
}

/// Run the headless mock VR app generating animated stereo scenes & polling tracking over local IPC.
pub fn run_mock_vr(cfg: &MockVrConfig) -> Result<MockVrReport, String> {
    let ipc_dir = cfg.ipc_dir.clone().unwrap_or_else(resolve_default_ipc_dir);
    let pose_sock = ipc_dir.join("pose.sock");
    let frame_sock = ipc_dir.join("frame.sock");

    let connect_deadline = Instant::now() + Duration::from_secs(10);
    let mut pose_client = loop {
        match PoseV2Client::connect_timeout(&pose_sock, Duration::from_millis(500)) {
            Ok(c) => break c,
            Err(_) if Instant::now() < connect_deadline => {
                std::thread::sleep(Duration::from_millis(100));
            }
            Err(e) => {
                return Err(format!(
                    "connect pose.sock ({}) failed: {e}",
                    pose_sock.display()
                ));
            }
        }
    };

    let frame_client = loop {
        match FrameIpcClient::connect_timeout(&frame_sock, Duration::from_millis(500)) {
            Ok(c) => break c,
            Err(_) if Instant::now() < connect_deadline => {
                std::thread::sleep(Duration::from_millis(100));
            }
            Err(e) => {
                return Err(format!(
                    "connect frame.sock ({}) failed: {e}",
                    frame_sock.display()
                ));
            }
        }
    };

    let w = cfg.width.max(64);
    let h = cfg.height.max(64);
    let left_rgba = generate_checkerboard_rgba(w, h, false);
    let right_rgba = generate_checkerboard_rgba(w, h, true);

    let left_fd =
        create_raw_rgba_memfd(&left_rgba).map_err(|e| format!("left memfd failed: {e}"))?;
    let right_fd =
        create_raw_rgba_memfd(&right_rgba).map_err(|e| format!("right memfd failed: {e}"))?;

    let mem_size = left_rgba.len() as u64;
    let left_img_id = 0x8000_0000_0000_0001_u64;
    let right_img_id = 0x8000_0000_0000_0002_u64;
    frame_client
        .upload_raw_image(
            UploadRawImageMsg {
                image_id: left_img_id,
                width: w,
                height: h,
                mem_size,
            },
            &left_fd,
            false,
        )
        .map_err(|e| format!("upload left raw image failed: {e}"))?;
    frame_client
        .upload_raw_image(
            UploadRawImageMsg {
                image_id: right_img_id,
                width: w,
                height: h,
                mem_size,
            },
            &right_fd,
            false,
        )
        .map_err(|e| format!("upload right raw image failed: {e}"))?;

    if !cfg.quiet {
        eprintln!(
            "[mock-vr] connected to {} ({}x{} @ {}Hz)",
            ipc_dir.display(),
            w,
            h,
            cfg.fps
        );
    }

    let clock = SystemMonotonicClock;
    let frame_period = Duration::from_nanos(1_000_000_000 / u64::from(cfg.fps.max(1)));
    let start = Instant::now();
    let mut next_tick = start;
    let mut cursor = PoseCursor::EMPTY;
    let mut frame_id = 1_u64;
    let mut last_yaw = 0.0_f32;
    let mut last_pitch = 0.0_f32;

    let mut report = MockVrReport {
        ipc_dir,
        ..MockVrReport::default()
    };

    let mut next_haptic = start + Duration::from_secs(1);

    while Instant::now().duration_since(start) < cfg.duration {
        let now = Instant::now();
        if now < next_tick {
            std::thread::sleep((next_tick - now).min(Duration::from_millis(5)));
            continue;
        }
        next_tick += frame_period;
        if next_tick + frame_period < now {
            next_tick = now + frame_period;
        }

        report.pose_samples_polled = report.pose_samples_polled.saturating_add(1);
        let mut pose_seq = 0_u32;
        if let Ok(reply) = pose_client.request_latest_timeout(cursor, Duration::from_millis(5)) {
            cursor = cursor.after(reply.head);
            match reply.head.state {
                PoseReplyState::Updated(upd) => {
                    report.pose_updates_seen = report.pose_updates_seen.saturating_add(1);
                    pose_seq = upd.sequence;
                    let q = upd.head.pose.orientation;
                    last_yaw = (2.0 * (q[3] * q[1] + q[0] * q[2])).clamp(-0.5_f32, 0.5_f32);
                    last_pitch = (2.0 * (q[3] * q[0] - q[1] * q[2])).clamp(-0.5_f32, 0.5_f32);
                }
                PoseReplyState::Unchanged(upd) => {
                    pose_seq = upd.sequence;
                }
                _ => {}
            }
        }

        while let Ok(Some(fb)) = frame_client.try_recv_feedback() {
            report.feedback_received = report.feedback_received.saturating_add(1);
            if let Some(pct) = fb_drs_pct(&fb, w) {
                report.last_drs_scale_pct = Some(pct);
            }
        }

        if cfg.enable_overlay && frame_id % 15 == 1 {
            let phase = (frame_id as f32 * 0.05).sin() * 0.05;
            if frame_client
                .update_overlay_layer(
                    OverlayLayerMsg {
                        slot: 0,
                        visible: true,
                        transform_mode: OVERLAY_TRANSFORM_HEAD_RELATIVE,
                        image_id: left_img_id,
                        sort_order: 1,
                        width_meters: 1.4,
                        color_rgba: [1.0, 1.0, 1.0, 0.85],
                        uv_bounds: [0.0, 0.0, 1.0, 1.0],
                        position: [phase, 0.0, -1.5],
                        orientation: [0.0, 0.0, 0.0, 1.0],
                        texel_aspect: 1.0,
                        flags: 0,
                    },
                    true,
                )
                .is_ok()
            {
                report.overlays_sent = report.overlays_sent.saturating_add(1);
            }
        }

        if cfg.enable_haptics && now >= next_haptic {
            let cmd = HapticPulseCmd {
                controller: if (frame_id / 30).is_multiple_of(2) {
                    1
                } else {
                    0
                },
                amplitude: 0.6,
                frequency_hz: 160.0,
                duration_s: 0.025,
                start_offset_s: 0.0,
            };
            if pose_client
                .send_haptic_timeout(cursor, cmd, Duration::from_millis(5))
                .is_ok()
            {
                report.haptics_sent = report.haptics_sent.saturating_add(1);
            }
            next_haptic = now + Duration::from_millis(500);
        }

        let now_ns = clock.now().map_or(0_i64, |t| t.as_nanos() as i64);
        let t = now.duration_since(start).as_secs_f32();
        let du = (last_yaw * 0.25 + 0.08 * t.sin()).clamp(-0.18, 0.18);
        let dv = (last_pitch * 0.25 + 0.06 * t.cos()).clamp(-0.18, 0.18);
        let left_uv = [0.2 + du, 0.2 + dv, 0.8 + du, 0.8 + dv];
        let right_uv = [0.18 + du, 0.2 + dv, 0.78 + du, 0.8 + dv];

        let left_res = frame_client.submit_eye(
            SubmitEyeMsg {
                frame_id,
                eye: 0,
                image_id: left_img_id,
                uv_bounds: left_uv,
                pose_sequence: pose_seq,
                submitted_at_pc_ns: now_ns,
                has_acquire_sync_fd: false,
                render_work_ns: 250_000,
                deadline_missed: false,
            },
            None,
            true,
        );
        let right_res = frame_client.submit_eye(
            SubmitEyeMsg {
                frame_id,
                eye: 1,
                image_id: right_img_id,
                uv_bounds: right_uv,
                pose_sequence: pose_seq,
                submitted_at_pc_ns: now_ns,
                has_acquire_sync_fd: false,
                render_work_ns: 250_000,
                deadline_missed: false,
            },
            None,
            true,
        );

        let left_ok = left_res.is_ok();
        let right_ok = right_res.is_ok();
        if left_ok {
            report.eyes_submitted = report.eyes_submitted.saturating_add(1);
        }
        if right_ok {
            report.eyes_submitted = report.eyes_submitted.saturating_add(1);
        }
        if left_ok && right_ok {
            report.frame_pairs_submitted = report.frame_pairs_submitted.saturating_add(1);
        } else if let Err(err) = left_res.and(right_res) {
            if matches!(
                err.kind(),
                std::io::ErrorKind::BrokenPipe
                    | std::io::ErrorKind::ConnectionReset
                    | std::io::ErrorKind::NotConnected
                    | std::io::ErrorKind::UnexpectedEof
            ) {
                if report.frame_pairs_submitted == 0 {
                    return Err(format!("frame IPC disconnected before any frame pair: {err}"));
                }
                break;
            }
        }
        frame_id = frame_id.saturating_add(1);
    }

    Ok(report)
}

fn fb_drs_pct(fb: &ServerFrameFeedbackMsg, base_eye_width: u32) -> Option<u32> {
    if fb.recommended_eye_width > 0 && base_eye_width > 0 {
        Some((fb.recommended_eye_width.saturating_mul(100)) / base_eye_width)
    } else {
        None
    }
}

fn generate_checkerboard_rgba(width: u32, height: u32, right_eye: bool) -> Vec<u8> {
    let mut buf = vec![0u8; (width * height * 4) as usize];
    let tile = 64_u32;
    let eye_tint = if right_eye { 40_u8 } else { 0_u8 };
    for y in 0..height {
        for x in 0..width {
            let idx = ((y * width + x) * 4) as usize;
            let checker = ((x / tile) + (y / tile)).is_multiple_of(2);
            let border = x < 8 || y < 8 || x + 8 >= width || y + 8 >= height;
            let crosshair = (x as i32 - (width / 2) as i32).abs() < 4
                || (y as i32 - (height / 2) as i32).abs() < 4;

            let (r, g, b) = if border {
                (240, 60, 60)
            } else if crosshair {
                (60, 240, 240)
            } else if checker {
                (200_u8.saturating_sub(eye_tint), 220, 235)
            } else {
                (28, 42_u8.saturating_add(eye_tint), 68)
            };
            buf[idx] = r;
            buf[idx + 1] = g;
            buf[idx + 2] = b;
            buf[idx + 3] = 255;
        }
    }
    buf
}
