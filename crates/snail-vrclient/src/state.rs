//! Shared runtime state backing all OpenVR interfaces exposed by `snail-vrclient`.

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use snail_core::{PoseComponentState, PoseSample, PoseValidity};
use snail_local_ipc::{
    create_raw_rgba_memfd, touch_plus_buttons, HapticPulseCmd, OverlayLayerMsg, PoseReplyState,
    SubmitEyeMsg, TouchPlusControllerState, UnregisterImageMsg, UploadRawImageMsg,
    MAX_COMPOSITOR_OVERLAY_SLOTS,
};

use crate::abi::*;
use crate::actions_json::{ActionKind, HandSide, InputActionRegistry};
use crate::math::{
    apply_local_pose_transform, controller_trim_transform, eye_to_head_transform,
    identity_matrix34, mul_mat34, sample_to_tracked_pose, sample_to_tracked_pose_with_fallback,
};
use crate::overlays::{
    load_overlay_image_rgba, OverlayStore, SavedVulkanTex, AUX_OWNER_OVERLAY_BASE,
    AUX_OWNER_SKYBOX_BASE,
};
use crate::resize_settle::{ResizeSettle, SettleDecision};
use crate::space_drag::{SpaceDrag, SpaceKey};
use crate::touch_geometry::grip_to_raw;
use crate::vk_export::VulkanExportBridge;
use crate::worker::{
    push_event_bounded, push_section_setting_changed, FrameWorkItem, IpcWorkers,
    SharedRuntimeFeedback, VrClientRenderTargetSink, MAX_EVENT_QUEUE,
};

const SEATED_TO_STANDING_Y_METERS: f32 = 1.60;
const POSE_GRACE_WINDOW: Duration = Duration::from_secs(4);

#[derive(Clone, Copy)]
struct CachedGoodPose {
    at: Instant,
    head: PoseSample,
    left: TouchPlusControllerState,
    right: TouchPlusControllerState,
    seq: u32,
}

/// Environment variables of the old hand-tuned calibration. They are ignored now; a warning
/// keeps a stale launch option from going unnoticed.
const LEGACY_CTRL_ENV: [&str; 4] = [
    "SNAILXR_CTRL_PITCH_DEG",
    "SNAILXR_CTRL_YAW_DEG",
    "SNAILXR_CTRL_ROLL_DEG",
    "SNAILXR_CTRL_OFFSET_XYZ",
];

fn warn_legacy_ctrl_env() {
    for var in LEGACY_CTRL_ENV {
        if std::env::var_os(var).is_some() {
            eprintln!(
                "[snail-vrclient] {var} is ignored: controller poses use the exact SteamVR Touch geometry (use trim_* in SNAILXR_CTRL_CAL_FILE for debugging)"
            );
        }
    }
}

fn parse_offset_xyz(raw: &str) -> Option<[f32; 3]> {
    let mut parts = raw.split(',');
    let (Some(x), Some(y), Some(z), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return None;
    };
    let xyz = [
        x.trim().parse::<f32>().ok()?,
        y.trim().parse::<f32>().ok()?,
        z.trim().parse::<f32>().ok()?,
    ];
    xyz.iter()
        .all(|v| v.is_finite() && v.abs() <= 0.25)
        .then_some(xyz)
}

fn resolve_ctrl_cal_path() -> Option<PathBuf> {
    std::env::var_os("SNAILXR_CTRL_CAL_FILE")
        .filter(|p| !p.is_empty())
        .map(PathBuf::from)
}

/// `[left, right]` local transforms from OpenXR grip to OpenVR `/pose/raw`, with an optional
/// debug trim applied in the raw frame: `grip_to_raw(side) · trim(side)`.
fn controller_local_xfs(trim_euler_deg: [f32; 3], trim_offset_m: [f32; 3]) -> [HmdMatrix34_t; 2] {
    [HandSide::Left, HandSide::Right].map(|side| {
        mul_mat34(
            &grip_to_raw(side),
            &controller_trim_transform(side == HandSide::Right, trim_euler_deg, trim_offset_m),
        )
    })
}

/// Parses `SNAILXR_CTRL_CAL_FILE` contents into `(trim_euler_deg, trim_offset_m)`.
/// Missing or invalid keys default to zero; legacy keys are ignored with a warning.
fn parse_ctrl_cal_contents(contents: &str) -> ([f32; 3], [f32; 3]) {
    let mut trim = [0.0_f32; 3];
    let mut trim_offset = [0.0_f32; 3];
    for line in contents.lines() {
        let line = line.split('#').next().unwrap_or("").trim();
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let k = k.trim();
        let v = v.trim();
        let parse_ang = |s: &str| {
            s.parse::<f32>()
                .ok()
                .filter(|a| a.is_finite() && (-180.0..=180.0).contains(a))
        };
        let angle_slot = match k {
            "trim_pitch" => Some(&mut trim[0]),
            "trim_yaw" => Some(&mut trim[1]),
            "trim_roll" => Some(&mut trim[2]),
            _ => None,
        };
        if let Some(slot) = angle_slot {
            if let Some(a) = parse_ang(v) {
                *slot = a;
            }
            continue;
        }
        match k {
            "trim_offset" => {
                if let Some(o) = parse_offset_xyz(v) {
                    trim_offset = o;
                }
            }
            "wrist_pitch" | "wrist_yaw" | "wrist_roll" | "wrist_offset" => eprintln!(
                "[snail-vrclient] ctrl cal key `{k}` is ignored: the hand skeleton uses the SteamVR reference wrist"
            ),
            "pitch" | "yaw" | "roll" | "offset" => eprintln!(
                "[snail-vrclient] ctrl cal key `{k}` is ignored: the base is the exact SteamVR Touch geometry; use trim_{k} (relative, default 0)"
            ),
            _ => {}
        }
    }
    (trim, trim_offset)
}

/// Controller pose conversion state. The base is the exact SteamVR Touch geometry
/// ([`crate::touch_geometry`]); `SNAILXR_CTRL_CAL_FILE` can only add a debug trim on top
/// (`trim_pitch`, `trim_yaw`, `trim_roll` in degrees, `trim_offset = x,y,z` in metres; all
/// zero by default). The file is re-read every 200 ms while it changes.
struct LiveControllerCal {
    local_xf: [HmdMatrix34_t; 2],
    cal_path: Option<PathBuf>,
    last_check_ms: u64,
    last_contents: String,
}

impl LiveControllerCal {
    fn new() -> Self {
        let mut cal = Self {
            local_xf: controller_local_xfs([0.0; 3], [0.0; 3]),
            cal_path: resolve_ctrl_cal_path(),
            last_check_ms: 0,
            last_contents: String::new(),
        };
        cal.poll_reload(true);
        cal
    }

    fn poll_reload(&mut self, force: bool) {
        let Some(path) = self.cal_path.as_ref() else {
            return;
        };
        let now_ms = monotonic_now_ns() / 1_000_000;
        if !force && now_ms.saturating_sub(self.last_check_ms) < 200 {
            return;
        }
        self.last_check_ms = now_ms;
        let Ok(contents) = std::fs::read_to_string(path) else {
            return;
        };
        if contents == self.last_contents {
            return;
        }
        self.last_contents = contents.clone();
        let (trim, trim_offset) = parse_ctrl_cal_contents(&contents);
        self.local_xf = controller_local_xfs(trim, trim_offset);
        eprintln!(
            "[snail-vrclient] live ctrl cal reloaded ({}): trim pitch/yaw/roll={trim:?} trim_offset={trim_offset:?}",
            path.display()
        );
    }
}

fn log_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var_os("SNAILXR_LOG").is_some_and(|v| v != "0"))
}

fn zero_velocities(mut pose: TrackedDevicePose_t) -> TrackedDevicePose_t {
    pose.vVelocity = HmdVector3_t::default();
    pose.vAngularVelocity = HmdVector3_t::default();
    pose
}

/// Adds `offset` to the translation of a valid pose.
fn translate_pose(pose: &mut TrackedDevicePose_t, offset: [f32; 3]) {
    if !pose.bPoseIsValid || offset == [0.0; 3] {
        return;
    }
    for (row, delta) in offset.iter().enumerate() {
        pose.mDeviceToAbsoluteTracking.m[row][3] += delta;
    }
}

/// Space drag at the output of `snapshot_poses`: translates the world by the
/// drag offset and strips the synthetic bits so games never see them. The raw
/// pose slot and the render pose echoed to the headset stay untouched.
/// `poses` are head, left, right; `ctrls` are left, right.
fn apply_space_drag(
    drag: &mut SpaceDrag,
    key: Option<SpaceKey>,
    poses: [&mut TrackedDevicePose_t; 3],
    ctrls: [TouchPlusControllerState; 2],
) -> [TouchPlusControllerState; 2] {
    let left = ctrls[0];
    let hold = left.connected && left.buttons_pressed & touch_plus_buttons::SPACE_DRAG_HOLD != 0;
    let reset = left.connected && left.buttons_pressed & touch_plus_buttons::SPACE_DRAG_RESET != 0;
    let left_raw = (left.connected && left.sample.validity.position.is_tracked())
        .then_some(left.sample.pose.position);
    let offset = drag.update(key, hold, reset, left_raw);
    for pose in poses {
        translate_pose(pose, offset);
    }
    ctrls.map(|mut c| {
        c.buttons_pressed &= !touch_plus_buttons::SPACE_DRAG_MASK;
        c.buttons_touched &= !touch_plus_buttons::SPACE_DRAG_MASK;
        c
    })
}

fn neutralize_controller_inputs(mut ctrl: TouchPlusControllerState) -> TouchPlusControllerState {
    ctrl.buttons_pressed = 0;
    ctrl.buttons_touched = 0;
    ctrl.trigger = 0.0;
    ctrl.grip = 0.0;
    ctrl.thumbstick = [0.0; 2];
    ctrl
}

fn resolve_ipc_socket(env_vars: &[&str], filename: &str) -> Option<PathBuf> {
    for var in env_vars {
        if let Some(val) = std::env::var_os(var) {
            if !val.is_empty() {
                return Some(PathBuf::from(val));
            }
        }
    }
    // Same order as `snail-server`'s default: the home path is the one a
    // Proton (`pressure-vessel`) game can see, so it must win over a stale
    // socket left in `$XDG_RUNTIME_DIR` by an older server.
    let mut candidates = Vec::new();
    if let Some(home) = std::env::var_os("HOME") {
        candidates.push(
            PathBuf::from(home)
                .join(".local/share/snailxr/run")
                .join(filename),
        );
    }
    if let Some(xdg) = std::env::var_os("XDG_RUNTIME_DIR") {
        candidates.push(PathBuf::from(xdg).join("snailxr").join(filename));
    }
    candidates.into_iter().find(|p| p.exists())
}

fn env_fov4(var: &str, default: [f32; 4]) -> [f32; 4] {
    let Ok(raw) = std::env::var(var) else {
        return default;
    };
    let mut vals = raw.split(',').filter_map(|s| s.trim().parse::<f32>().ok());
    if let (Some(l), Some(r), Some(u), Some(d), None) = (
        vals.next(),
        vals.next(),
        vals.next(),
        vals.next(),
        vals.next(),
    ) {
        if [l, r, u, d].iter().all(|v| v.is_finite() && v.abs() < 1.55)
            && l < 0.0
            && r > 0.0
            && u > 0.0
            && d < 0.0
        {
            return [l, r, u, d];
        }
    }
    default
}

fn monotonic_now_ns() -> u64 {
    snail_local_ipc::SystemMonotonicClock
        .now()
        .map(|t| t.as_nanos())
        .unwrap_or(0)
}

/// Global singleton backing both `VRClientCore` and `FnTable:` interfaces in OpenVR C API.
static GLOBAL_CLIENT: Mutex<Option<Arc<VrClientState>>> = Mutex::new(None);

pub fn get_or_init_global_state(app_type: EVRApplicationType) -> Arc<VrClientState> {
    let mut guard = GLOBAL_CLIENT.lock().expect("global client lock poisoned");
    if let Some(existing) = guard.as_ref() {
        existing.set_app_type(app_type);
        return existing.clone();
    }
    let state = Arc::new(VrClientState::new(app_type));
    *guard = Some(state.clone());
    state
}

pub fn peek_global_state() -> Option<Arc<VrClientState>> {
    GLOBAL_CLIENT.lock().ok().and_then(|g| g.clone())
}

pub fn shutdown_global_state() {
    let taken = GLOBAL_CLIENT.lock().ok().and_then(|mut g| g.take());
    if let Some(state) = taken {
        state.shutdown();
    }
}

pub fn is_hmd_present_probe() -> bool {
    if let Some(s) = peek_global_state() {
        return s.feedback.hmd_connected.load(Ordering::Acquire);
    }
    // Outside Init/Cleanup: HMD is considered present unless explicitly disabled via env.
    std::env::var("SNAILXR_HMD_PRESENT")
        .map(|v| v != "0" && !v.eq_ignore_ascii_case("false"))
        .unwrap_or(true)
}

#[derive(Default)]
struct CompositorFrameState {
    last_render_poses: [TrackedDevicePose_t; 3],
    last_game_poses: [TrackedDevicePose_t; 3],
    last_wait_pose_seq: u32,
    submitted_eye_mask: u8,
    pending_left: Option<SubmitEyeMsg>,
    pending_right: Option<SubmitEyeMsg>,
    vk_bridge: Option<VulkanExportBridge>,
    last_wait_instant: Option<Instant>,
    last_wait_end_ns: u64,
    last_wait_pace_divisor: u32,
    last_wait_overrun: bool,
    controller_packet_num: u32,
    resize_settle: ResizeSettle,
}

#[derive(Default)]
struct SettingsStore {
    bools: HashMap<(String, String), bool>,
    ints: HashMap<(String, String), i32>,
    floats: HashMap<(String, String), f32>,
    strings: HashMap<(String, String), String>,
}

pub struct VrClientState {
    pub app_type: AtomicU32,
    pub initialized: AtomicBool,
    pub started_at: Instant,
    pub tracking_origin: AtomicU32,
    pub frame_index: AtomicU64,
    pub timing_mode: AtomicU32,
    pub eye_fov_rad: [[f32; 4]; 2], // [Left, Right] OpenXR order [left, right, up, down]
    pub feedback: Arc<SharedRuntimeFeedback>,
    workers: Mutex<Option<IpcWorkers>>,
    compositor: Mutex<CompositorFrameState>,
    events: Arc<Mutex<VecDeque<VREvent_t>>>,
    settings: Mutex<SettingsStore>,
    pub input: Mutex<InputActionRegistry>,
    auto_manifest_attempted: AtomicBool,
    pub overlays: Mutex<OverlayStore>,
    last_sent_overlays: Mutex<[Option<OverlayLayerMsg>; MAX_COMPOSITOR_OVERLAY_SLOTS]>,
    last_valid_hmd_position: Mutex<[f32; 3]>,
    last_good_pose: Mutex<Option<CachedGoodPose>>,
    controller_cal: Mutex<LiveControllerCal>,
    seated_zero_y: Mutex<f32>,
    space_drag: Mutex<SpaceDrag>,
}

impl VrClientState {
    pub fn new(app_type: EVRApplicationType) -> Self {
        let feedback = Arc::new(SharedRuntimeFeedback::default());
        let pose_sock = resolve_ipc_socket(
            &["SNAILXR_POSE_V2_SOCKET", "SNAILXR_POSE_SOCKET"],
            "pose.sock",
        );
        let frame_sock = resolve_ipc_socket(&["SNAILXR_FRAME_SOCKET"], "frame.sock");
        if std::env::var_os("SNAILXR_LOG").is_some_and(|v| v != "0") {
            eprintln!(
                "[snail-vrclient] init app_type={app_type} pose_sock={pose_sock:?} frame_sock={frame_sock:?}"
            );
        }

        let mut initial_events = VecDeque::with_capacity(MAX_EVENT_QUEUE);
        for dev in 0..=2_u32 {
            initial_events.push_back(VREvent_t {
                eventType: VREvent_TrackedDeviceActivated as u32,
                trackedDeviceIndex: dev,
                eventAgeSeconds: 0.0,
                data: VREvent_Data_t::default(),
            });
        }
        initial_events.push_back(VREvent_t {
            eventType: VREvent_TrackedDeviceUserInteractionStarted as u32,
            trackedDeviceIndex: K_TRACKED_DEVICE_INDEX_HMD,
            eventAgeSeconds: 0.0,
            data: VREvent_Data_t::default(),
        });
        let events = Arc::new(Mutex::new(initial_events));
        let workers = IpcWorkers::start(pose_sock, frame_sock, feedback.clone(), events.clone());

        // Quest 3S measured OpenXR panel FOV in radians ([left, right, up, down]).
        let left_fov = env_fov4(
            "SNAILXR_FOV_LEFT",
            [
                -0.855_211_3_f32,
                std::f32::consts::FRAC_PI_4,
                0.837_758_06,
                -0.872_664_63,
            ],
        );
        let right_fov = env_fov4(
            "SNAILXR_FOV_RIGHT",
            [
                -std::f32::consts::FRAC_PI_4,
                0.855_211_3,
                0.837_758_06,
                -0.872_664_63,
            ],
        );

        warn_legacy_ctrl_env();

        Self {
            app_type: AtomicU32::new(app_type as u32),
            initialized: AtomicBool::new(true),
            started_at: Instant::now(),
            tracking_origin: AtomicU32::new(TrackingUniverseStanding as u32),
            frame_index: AtomicU64::new(0),
            timing_mode: AtomicU32::new(VRCompositorTimingMode_Implicit as u32),
            eye_fov_rad: [left_fov, right_fov],
            feedback,
            workers: Mutex::new(Some(workers)),
            compositor: Mutex::new(CompositorFrameState::default()),
            events,
            settings: Mutex::new(SettingsStore::default()),
            input: Mutex::new(InputActionRegistry::new()),
            auto_manifest_attempted: AtomicBool::new(false),
            overlays: Mutex::new(OverlayStore::new()),
            last_sent_overlays: Mutex::new([None; MAX_COMPOSITOR_OVERLAY_SLOTS]),
            last_valid_hmd_position: Mutex::new([0.0, SEATED_TO_STANDING_Y_METERS, 0.0]),
            last_good_pose: Mutex::new(None),
            controller_cal: Mutex::new(LiveControllerCal::new()),
            seated_zero_y: Mutex::new(SEATED_TO_STANDING_Y_METERS),
            space_drag: Mutex::new(SpaceDrag::default()),
        }
    }

    pub fn seated_zero_y(&self) -> f32 {
        *self.seated_zero_y.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn reset_seated_zero_pose(&self) {
        let hmd_y = self
            .last_valid_hmd_position
            .lock()
            .unwrap_or_else(|e| e.into_inner())[1];
        let calibrated = if hmd_y.is_finite() && (0.4..=2.5).contains(&hmd_y) {
            hmd_y
        } else {
            SEATED_TO_STANDING_Y_METERS
        };
        *self.seated_zero_y.lock().unwrap_or_else(|e| e.into_inner()) = calibrated;
        self.push_event(VREvent_t {
            eventType: VREvent_SeatedZeroPoseReset as u32,
            trackedDeviceIndex: K_TRACKED_DEVICE_INDEX_HMD,
            eventAgeSeconds: 0.0,
            data: VREvent_Data_t::default(),
        });
    }

    pub fn render_target_sink(&self) -> VrClientRenderTargetSink {
        VrClientRenderTargetSink::new(self.feedback.clone(), self.events.clone())
    }

    pub fn notify_setting_changed(&self) {
        push_section_setting_changed(&self.events);
    }

    pub fn set_app_type(&self, app_type: EVRApplicationType) {
        self.app_type.store(app_type as u32, Ordering::Release);
    }

    pub fn shutdown(&self) {
        self.initialized.store(false, Ordering::Release);
        if let Ok(mut comp) = self.compositor.lock() {
            comp.vk_bridge.take();
        }
        if let Ok(mut w) = self.workers.lock() {
            if let Some(mut workers) = w.take() {
                workers.shutdown();
            }
        }
    }

    pub fn push_event(&self, evt: VREvent_t) {
        push_event_bounded(&self.events, evt);
    }

    pub fn poll_next_event(&self) -> Option<VREvent_t> {
        self.events.lock().ok()?.pop_front()
    }

    pub fn snapshot_poses(
        &self,
        origin: ETrackingUniverseOrigin,
    ) -> ([TrackedDevicePose_t; 3], [TouchPlusControllerState; 2], u32) {
        let reply = self
            .workers
            .lock()
            .ok()
            .and_then(|w| w.as_ref().map(IpcWorkers::latest_pose_snapshot))
            .flatten();

        let seated_offset = if origin == TrackingUniverseSeated {
            -self.seated_zero_y()
        } else {
            0.0
        };

        match reply {
            Some(r) => {
                let mut space_key: Option<SpaceKey> = None;
                let (head_sample, left_ctrl, right_ctrl, seq, held_from_grace) = match r.head.state
                {
                    PoseReplyState::Updated(u) | PoseReplyState::Unchanged(u) => {
                        space_key = Some((u.session_id, u.reference_space_generation.get()));
                        if let Ok(mut good) = self.last_good_pose.lock() {
                            *good = Some(CachedGoodPose {
                                at: Instant::now(),
                                head: u.head,
                                left: r.left,
                                right: r.right,
                                seq: u.sequence,
                            });
                        }
                        (Some(u.head), r.left, r.right, u.sequence, false)
                    }
                    PoseReplyState::NoSample
                    | PoseReplyState::Invalidated(_)
                    | PoseReplyState::Busy => {
                        // Hold the last valid HMD & controller poses across brief Wi-Fi
                        // blips so games like VRChat do not snap to origin or trigger AFK.
                        let grace = self
                            .last_good_pose
                            .lock()
                            .ok()
                            .and_then(|g| *g)
                            .filter(|c| c.at.elapsed() < POSE_GRACE_WINDOW);
                        if let Some(cached) = grace {
                            (
                                Some(cached.head),
                                neutralize_controller_inputs(cached.left),
                                neutralize_controller_inputs(cached.right),
                                cached.seq,
                                true,
                            )
                        } else {
                            (None, r.left, r.right, 0, false)
                        }
                    }
                };
                let fallback_pos = {
                    let mut cached = self
                        .last_valid_hmd_position
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    if let Some(sample) = head_sample {
                        if sample.validity.position.is_valid()
                            && sample.pose.position.iter().all(|v| v.is_finite())
                        {
                            *cached = sample.pose.position;
                        }
                    }
                    *cached
                };
                let mut head = sample_to_tracked_pose_with_fallback(
                    head_sample,
                    self.feedback.hmd_connected.load(Ordering::Acquire),
                    seated_offset,
                    Some(fallback_pos),
                );
                let ctrl_xf = {
                    let mut cal = self
                        .controller_cal
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    cal.poll_reload(false);
                    cal.local_xf
                };
                let mut left = apply_local_pose_transform(
                    sample_to_tracked_pose(
                        left_ctrl.connected.then_some(left_ctrl.sample),
                        left_ctrl.connected,
                        seated_offset,
                    ),
                    &ctrl_xf[0],
                );
                let mut right = apply_local_pose_transform(
                    sample_to_tracked_pose(
                        right_ctrl.connected.then_some(right_ctrl.sample),
                        right_ctrl.connected,
                        seated_offset,
                    ),
                    &ctrl_xf[1],
                );
                if held_from_grace {
                    head = zero_velocities(head);
                    left = zero_velocities(left);
                    right = zero_velocities(right);
                }
                let ctrls = {
                    let mut drag = self.space_drag.lock().unwrap_or_else(|e| e.into_inner());
                    apply_space_drag(
                        &mut drag,
                        space_key,
                        [&mut head, &mut left, &mut right],
                        [left_ctrl, right_ctrl],
                    )
                };
                ([head, left, right], ctrls, seq)
            }
            None => {
                // Before first live Quest packet arrives, report a clean neutral identity HMD pose
                // if HMD presence is active so scene startup tests do not fail closed on zero init.
                let fallback_head = sample_to_tracked_pose(
                    Some(PoseSample {
                        pose: snail_core::Pose {
                            position: [
                                0.0,
                                if origin == TrackingUniverseSeated {
                                    0.0
                                } else {
                                    SEATED_TO_STANDING_Y_METERS
                                },
                                0.0,
                            ],
                            ..snail_core::Pose::IDENTITY
                        },
                        validity: PoseValidity {
                            position: PoseComponentState::Valid,
                            orientation: PoseComponentState::Valid,
                            linear_velocity_valid: false,
                            angular_velocity_valid: false,
                        },
                        predicted: false,
                    }),
                    self.feedback.hmd_connected.load(Ordering::Acquire),
                    0.0,
                );
                let disconnected = sample_to_tracked_pose(None, false, 0.0);
                (
                    [fallback_head, disconnected, disconnected],
                    [TouchPlusControllerState::DISCONNECTED; 2],
                    0,
                )
            }
        }
    }

    pub fn controller_state_legacy(
        &self,
        dev_idx: TrackedDeviceIndex_t,
    ) -> Option<VRControllerState001_t> {
        let side = match dev_idx {
            1 => 0,
            2 => 1,
            _ => return None,
        };
        let (_, ctrls, _) =
            self.snapshot_poses(self.tracking_origin.load(Ordering::Acquire) as i32);
        let ctrl = ctrls[side];
        if !ctrl.connected {
            return None;
        }
        let mut pressed = 0_u64;
        let mut touched = 0_u64;
        let map_bits = |src: u64| -> u64 {
            let mut out = 0_u64;
            if src & (touch_plus_buttons::A | touch_plus_buttons::X) != 0 {
                out |= 1_u64 << k_EButton_A;
            }
            if src & (touch_plus_buttons::B | touch_plus_buttons::Y | touch_plus_buttons::MENU) != 0
            {
                out |= 1_u64 << k_EButton_ApplicationMenu;
            }
            if src & touch_plus_buttons::SYSTEM != 0 {
                out |= 1_u64 << k_EButton_System;
            }
            if src & touch_plus_buttons::GRIP_CLICK != 0 {
                out |= 1_u64 << k_EButton_Grip;
            }
            if src & touch_plus_buttons::TRIGGER_CLICK != 0 {
                out |= 1_u64 << k_EButton_Axis1;
            }
            if src & touch_plus_buttons::THUMBSTICK_CLICK != 0 {
                out |= 1_u64 << k_EButton_Axis0;
            }
            out
        };
        pressed |= map_bits(ctrl.buttons_pressed);
        touched |= map_bits(ctrl.buttons_touched);
        let pkt = if let Ok(mut comp) = self.compositor.lock() {
            comp.controller_packet_num = comp.controller_packet_num.wrapping_add(1).max(1);
            comp.controller_packet_num
        } else {
            1
        };
        Some(VRControllerState001_t {
            unPacketNum: pkt,
            ulButtonPressed: pressed,
            ulButtonTouched: touched,
            rAxis: [
                VRControllerAxis_t {
                    x: ctrl.thumbstick[0],
                    y: ctrl.thumbstick[1],
                },
                VRControllerAxis_t {
                    x: ctrl.trigger,
                    y: 0.0,
                },
                VRControllerAxis_t {
                    x: ctrl.grip,
                    y: 0.0,
                },
                VRControllerAxis_t::default(),
                VRControllerAxis_t::default(),
            ],
        })
    }

    pub fn wait_get_poses(
        &self,
        render_out: &mut [TrackedDevicePose_t],
        game_out: &mut [TrackedDevicePose_t],
    ) -> EVRCompositorError {
        let origin = self.tracking_origin.load(Ordering::Acquire) as ETrackingUniverseOrigin;
        // Pace frame cadence lightly up to 1 vsync period without holding locks across sleep.
        // In SSW `locked_half` the period is two refreshes: the headset
        // synthesizes the refresh in between (RFC-0007 §4).
        let hz = self.feedback.refresh_hz().max(30.0);
        let pace_divisor = self.feedback.pace_divisor();
        let period = Duration::from_secs_f64(f64::from(pace_divisor) / f64::from(hz));
        let mut wait_overrun = false;
        let sleep_dur = {
            let Ok(mut comp) = self.compositor.lock() else {
                return VRCompositorError_RequestFailed;
            };
            let now = Instant::now();
            comp.submitted_eye_mask = 0;
            comp.pending_left = None;
            comp.pending_right = None;
            match comp.last_wait_instant {
                Some(prev) => {
                    let target = prev + period;
                    if target > now {
                        Some((target - now).min(period))
                    } else {
                        let late = now.saturating_duration_since(target);
                        // Flag real missed-vsync overruns (1.5 ms..2x period) without
                        // blaming the upcoming frame for multi-frame loading pauses.
                        wait_overrun =
                            late > Duration::from_micros(1_500) && late <= period.saturating_mul(2);
                        None
                    }
                }
                None => None,
            }
        };
        if let Some(d) = sleep_dur {
            std::thread::sleep(d);
        }

        let (poses, _, seq) = self.snapshot_poses(origin);
        self.log_pose_sample_periodic("WaitGetPoses", seq, origin, &poses);
        let frame_idx = self.frame_index.fetch_add(1, Ordering::AcqRel) + 1;
        let _ = frame_idx;
        let wait_end_ns = monotonic_now_ns();
        if let Ok(mut comp) = self.compositor.lock() {
            comp.last_wait_instant = Some(Instant::now());
            comp.last_wait_end_ns = wait_end_ns;
            comp.last_wait_pace_divisor = pace_divisor;
            comp.last_wait_overrun = wait_overrun;
            comp.last_render_poses = poses;
            comp.last_game_poses = poses;
            comp.last_wait_pose_seq = seq;
        }

        for (dst, src) in render_out.iter_mut().zip(poses.iter()) {
            *dst = *src;
        }
        for dst in render_out.iter_mut().skip(poses.len()) {
            *dst = TrackedDevicePose_t {
                mDeviceToAbsoluteTracking: identity_matrix34(),
                ..TrackedDevicePose_t::default()
            };
        }
        for (dst, src) in game_out.iter_mut().zip(poses.iter()) {
            *dst = *src;
        }
        for dst in game_out.iter_mut().skip(poses.len()) {
            *dst = TrackedDevicePose_t {
                mDeviceToAbsoluteTracking: identity_matrix34(),
                ..TrackedDevicePose_t::default()
            };
        }
        VRCompositorError_None
    }

    pub fn last_poses(
        &self,
        render_out: &mut [TrackedDevicePose_t],
        game_out: &mut [TrackedDevicePose_t],
    ) -> EVRCompositorError {
        let Ok(comp) = self.compositor.lock() else {
            return VRCompositorError_RequestFailed;
        };
        for (dst, src) in render_out.iter_mut().zip(comp.last_render_poses.iter()) {
            *dst = *src;
        }
        for dst in render_out.iter_mut().skip(comp.last_render_poses.len()) {
            *dst = TrackedDevicePose_t {
                mDeviceToAbsoluteTracking: identity_matrix34(),
                ..TrackedDevicePose_t::default()
            };
        }
        for (dst, src) in game_out.iter_mut().zip(comp.last_game_poses.iter()) {
            *dst = *src;
        }
        for dst in game_out.iter_mut().skip(comp.last_game_poses.len()) {
            *dst = TrackedDevicePose_t {
                mDeviceToAbsoluteTracking: identity_matrix34(),
                ..TrackedDevicePose_t::default()
            };
        }
        VRCompositorError_None
    }

    pub fn last_pose_for_index(
        &self,
        idx: TrackedDeviceIndex_t,
    ) -> Result<(TrackedDevicePose_t, TrackedDevicePose_t), EVRCompositorError> {
        if idx as usize >= K_MAX_TRACKED_DEVICE_COUNT {
            return Err(VRCompositorError_IndexOutOfRange);
        }
        let Ok(comp) = self.compositor.lock() else {
            return Err(VRCompositorError_RequestFailed);
        };
        if (idx as usize) < comp.last_render_poses.len() {
            Ok((
                comp.last_render_poses[idx as usize],
                comp.last_game_poses[idx as usize],
            ))
        } else {
            let empty = TrackedDevicePose_t {
                mDeviceToAbsoluteTracking: identity_matrix34(),
                ..TrackedDevicePose_t::default()
            };
            Ok((empty, empty))
        }
    }

    pub fn clear_last_submitted_frame(&self) {
        if let Ok(mut comp) = self.compositor.lock() {
            comp.submitted_eye_mask = 0;
            comp.pending_left = None;
            comp.pending_right = None;
        }
    }

    pub fn submit_vulkan_eye(
        &self,
        eye: EVREye,
        tex: &VRVulkanTextureData_t,
        src_array_layer: u32,
        bounds: Option<&VRTextureBounds_t>,
    ) -> EVRCompositorError {
        let eye_u8 = match eye {
            Eye_Left => 0_u8,
            Eye_Right => 1_u8,
            _ => return VRCompositorError_InvalidTexture,
        };
        let uv_bounds = match bounds {
            Some(b) => {
                if ![b.uMin, b.vMin, b.uMax, b.vMax]
                    .iter()
                    .all(|v| v.is_finite())
                {
                    return VRCompositorError_InvalidBounds;
                }
                [b.uMin, b.vMin, b.uMax, b.vMax]
            }
            None => [0.0, 0.0, 1.0, 1.0],
        };
        let log = std::env::var_os("SNAILXR_LOG").is_some_and(|v| v != "0");
        if tex.m_nImage == 0 || tex.m_pDevice.is_null() || tex.m_pQueue.is_null() {
            if log {
                eprintln!(
                    "[snail-vrclient] submit eye={eye_u8} invalid null handle: img={} dev={:?} queue={:?}",
                    tex.m_nImage, tex.m_pDevice, tex.m_pQueue
                );
            }
            return VRCompositorError_InvalidTexture;
        }

        let bit = 1_u8 << eye_u8;
        let mut comp = match self.compositor.lock() {
            Ok(c) => c,
            Err(_) => return VRCompositorError_RequestFailed,
        };
        if (comp.submitted_eye_mask & bit) != 0 {
            return VRCompositorError_AlreadySubmitted;
        }

        // Reuse existing Vulkan bridge if matching VkDevice/queue family, else initialize cleanly.
        let need_new = !comp
            .vk_bridge
            .as_ref()
            .is_some_and(|b| b.matches_device(tex));
        if need_new {
            match VulkanExportBridge::for_texture(tex) {
                Ok(b) => comp.vk_bridge = Some(b),
                Err(e) => {
                    if log {
                        eprintln!("[snail-vrclient] VulkanExportBridge::for_texture error: {e}");
                    }
                    return VRCompositorError_InvalidTexture;
                }
            }
        }
        let outcome = match comp.vk_bridge.as_mut() {
            Some(bridge) => match bridge.submit_copy(eye_u8, tex, src_array_layer) {
                Ok(out) => out,
                Err(e) => {
                    if log {
                        eprintln!("[snail-vrclient] VulkanExportBridge::submit_copy error: {e}");
                    }
                    return VRCompositorError_InvalidTexture;
                }
            },
            None => return VRCompositorError_InvalidTexture,
        };

        let frame_id = self.frame_index.load(Ordering::Acquire).max(1);
        let pose_seq = if comp.last_wait_pose_seq != 0 || comp.last_wait_end_ns > 0 {
            comp.last_wait_pose_seq
        } else {
            self.snapshot_poses(self.tracking_origin.load(Ordering::Acquire) as i32)
                .2
        };
        let now_u64 = monotonic_now_ns();
        let now_ns = now_u64 as i64;
        let wait_end = comp.last_wait_end_ns;
        let render_work_ns = if wait_end > 0 {
            now_u64.saturating_sub(wait_end)
        } else {
            0
        };
        let refresh_mhz = self
            .feedback
            .refresh_millihz
            .load(Ordering::Acquire)
            .max(30_000);
        let frame_budget_ns = 1_000_000_000_000_u64 / u64::from(refresh_mhz)
            * u64::from(comp.last_wait_pace_divisor.max(1));
        let deadline_missed =
            render_work_ns > 0 && (comp.last_wait_overrun || render_work_ns > frame_budget_ns);
        if eye_u8 == 1 && render_work_ns > 0 {
            self.feedback
                .record_render_timing(render_work_ns, deadline_missed);
        }

        let submit_msg = SubmitEyeMsg {
            frame_id,
            eye: eye_u8,
            image_id: outcome.image_id,
            uv_bounds,
            pose_sequence: pose_seq,
            submitted_at_pc_ns: now_ns,
            has_acquire_sync_fd: outcome.sync_fd.is_some(),
            render_work_ns,
            deadline_missed,
        };
        // MB-3: the first frames at a new texture size may be unpainted (the game just
        // recreated its render targets). Accept them but do not send them to the server.
        let (settle, settle_report) =
            comp.resize_settle
                .on_submit(eye_u8, (tex.m_nWidth, tex.m_nHeight), now_u64);
        if let Some(report) = settle_report {
            eprintln!("[snail-vrclient] {}", report.log_line());
        }
        let skip_eye = settle == SettleDecision::Skip;
        comp.submitted_eye_mask |= bit;
        if !skip_eye {
            if eye_u8 == 0 {
                comp.pending_left = Some(submit_msg);
            } else {
                comp.pending_right = Some(submit_msg);
            }
        }
        drop(comp);

        if let Ok(w) = self.workers.lock() {
            if let Some(workers) = w.as_ref() {
                // Registration changes are always delivered (even when the eye is skipped).
                for unreg in outcome.unregisters {
                    workers.enqueue_frame(FrameWorkItem::UnregisterImage(unreg));
                }
                if let Some((msg, dmabuf_fd)) = outcome.register {
                    workers.enqueue_frame(FrameWorkItem::RegisterImage { msg, dmabuf_fd });
                }
                if !skip_eye {
                    workers.enqueue_frame(FrameWorkItem::SubmitEye {
                        msg: submit_msg,
                        acquire_sync_fd: outcome.sync_fd,
                    });
                }
            }
        }
        VRCompositorError_None
    }

    pub fn send_haptic(&self, controller: u8, start_s: f32, dur_s: f32, freq_hz: f32, amp: f32) {
        let cmd = HapticPulseCmd {
            controller,
            start_offset_s: start_s.max(0.0),
            duration_s: dur_s.max(0.0),
            frequency_hz: freq_hz.max(0.0),
            amplitude: amp.clamp(0.0, 1.0),
        };
        if !cmd.is_well_formed() {
            return;
        }
        if let Ok(w) = self.workers.lock() {
            if let Some(workers) = w.as_ref() {
                workers.enqueue_haptic(cmd);
            }
        }
    }

    pub fn get_eye_to_head(&self, eye: EVREye) -> HmdMatrix34_t {
        eye_to_head_transform(eye, self.feedback.ipd_meters())
    }

    pub fn tracked_device_class(&self, idx: TrackedDeviceIndex_t) -> ETrackedDeviceClass {
        match idx {
            0 => TrackedDeviceClass_HMD,
            1 | 2 => TrackedDeviceClass_Controller,
            _ => TrackedDeviceClass_Invalid,
        }
    }

    pub fn is_device_connected(&self, idx: TrackedDeviceIndex_t) -> bool {
        match idx {
            0 => self.feedback.hmd_connected.load(Ordering::Acquire),
            1 => self.snapshot_poses(TrackingUniverseStanding).1[0].connected,
            2 => self.snapshot_poses(TrackingUniverseStanding).1[1].connected,
            _ => false,
        }
    }

    pub fn string_property(
        &self,
        idx: TrackedDeviceIndex_t,
        prop: ETrackedDeviceProperty,
    ) -> Result<&'static str, ETrackedPropertyError> {
        match idx {
            0 => match prop {
                Prop_TrackingSystemName_String | Prop_ActualTrackingSystemName_String => {
                    Ok("oculus")
                }
                Prop_ModelNumber_String => Ok("Meta Quest 3S"),
                Prop_SerialNumber_String => Ok("SNAILXR-HMD-001"),
                Prop_RenderModelName_String => Ok("generic_hmd"),
                Prop_ManufacturerName_String => Ok("Oculus"),
                Prop_HardwareRevision_String | Prop_DriverVersion_String => Ok("0.1.0"),
                Prop_ResourceRoot_String => Ok("oculus"),
                Prop_RegisteredDeviceType_String => Ok("oculus/quest3s"),
                Prop_InputProfilePath_String => Ok("{generic}/input/generic_hmd_profile.json"),
                Prop_Audio_DefaultPlaybackDeviceId_String => Ok("snailXR (Audio)"),
                Prop_Audio_DefaultRecordingDeviceId_String => Ok("snailXR (Microphone)"),
                Prop_ExpectedControllerType_String => Ok("oculus_touch"),
                Prop_ControllerType_String => Ok("generic_hmd"),
                _ => Err(TrackedProp_UnknownProperty),
            },
            1 | 2 => match prop {
                Prop_TrackingSystemName_String | Prop_ActualTrackingSystemName_String => {
                    Ok("oculus")
                }
                Prop_ModelNumber_String => Ok(if idx == 1 {
                    "Oculus Quest2 (Left Controller)"
                } else {
                    "Oculus Quest2 (Right Controller)"
                }),
                Prop_SerialNumber_String => Ok(if idx == 1 {
                    "SNAILXR-CTRL-L"
                } else {
                    "SNAILXR-CTRL-R"
                }),
                Prop_AttachedDeviceId_String => Ok(if idx == 1 {
                    "SNAILXR-CTRL-L"
                } else {
                    "SNAILXR-CTRL-R"
                }),
                Prop_RenderModelName_String => Ok(if idx == 1 {
                    "oculus_quest2_controller_left"
                } else {
                    "oculus_quest2_controller_right"
                }),
                Prop_ManufacturerName_String => Ok("Oculus"),
                Prop_ResourceRoot_String => Ok("oculus"),
                Prop_RegisteredDeviceType_String => Ok(if idx == 1 {
                    "oculus/WMHD_Left"
                } else {
                    "oculus/WMHD_Right"
                }),
                Prop_InputProfilePath_String => Ok("{oculus}/input/oculus_touch_profile.json"),
                Prop_ControllerType_String => Ok("oculus_touch"),
                _ => Err(TrackedProp_UnknownProperty),
            },
            _ => Err(TrackedProp_InvalidDevice),
        }
    }

    pub fn float_property(
        &self,
        idx: TrackedDeviceIndex_t,
        prop: ETrackedDeviceProperty,
    ) -> Result<f32, ETrackedPropertyError> {
        match idx {
            0 => match prop {
                Prop_SecondsFromVsyncToPhotons_Float => Ok(0.011),
                Prop_DisplayFrequency_Float => Ok(self.feedback.refresh_hz()),
                Prop_UserIpdMeters_Float => Ok(self.feedback.ipd_meters()),
                Prop_UserHeadToEyeDepthMeters_Float => Ok(0.0),
                Prop_LensCenterLeftU_Float
                | Prop_LensCenterLeftV_Float
                | Prop_LensCenterRightU_Float
                | Prop_LensCenterRightV_Float => Ok(0.5),
                Prop_DeviceBatteryPercentage_Float => Ok(1.0),
                _ => Err(TrackedProp_UnknownProperty),
            },
            1 | 2 => match prop {
                Prop_DeviceBatteryPercentage_Float => Ok(1.0),
                _ => Err(TrackedProp_UnknownProperty),
            },
            _ => Err(TrackedProp_InvalidDevice),
        }
    }

    pub fn int32_property(
        &self,
        idx: TrackedDeviceIndex_t,
        prop: ETrackedDeviceProperty,
    ) -> Result<i32, ETrackedPropertyError> {
        match idx {
            0 => match prop {
                Prop_DeviceClass_Int32 => Ok(TrackedDeviceClass_HMD),
                Prop_ExpectedControllerCount_Int32 => Ok(2),
                Prop_HmdTrackingStyle_Int32 => Ok(3), // InsideOutCameras
                _ => Err(TrackedProp_UnknownProperty),
            },
            1 | 2 => match prop {
                Prop_DeviceClass_Int32 => Ok(TrackedDeviceClass_Controller),
                Prop_ControllerRoleHint_Int32 => Ok(if idx == 1 {
                    TrackedControllerRole_LeftHand
                } else {
                    TrackedControllerRole_RightHand
                }),
                Prop_Axis0Type_Int32 => Ok(k_eControllerAxis_Joystick),
                Prop_Axis1Type_Int32 | Prop_Axis2Type_Int32 => Ok(k_eControllerAxis_Trigger),
                _ => Err(TrackedProp_UnknownProperty),
            },
            _ => Err(TrackedProp_InvalidDevice),
        }
    }

    pub fn bool_property(
        &self,
        idx: TrackedDeviceIndex_t,
        prop: ETrackedDeviceProperty,
    ) -> Result<bool, ETrackedPropertyError> {
        match idx {
            0 => match prop {
                Prop_WillDriftInYaw_Bool
                | Prop_ReportsTimeSinceVSync_Bool
                | Prop_IsOnDesktop_Bool
                | Prop_DriverDirectModeSendsVsyncEvents_Bool => Ok(false),
                Prop_DeviceIsWireless_Bool
                | Prop_ContainsProximitySensor_Bool
                | Prop_DeviceProvidesBatteryStatus_Bool
                | Prop_DriverDisplaysIPDChanges_Bool => Ok(true),
                Prop_DeviceIsCharging_Bool => Ok(false),
                _ => Err(TrackedProp_UnknownProperty),
            },
            1 | 2 => match prop {
                Prop_WillDriftInYaw_Bool => Ok(false),
                Prop_DeviceIsWireless_Bool | Prop_DeviceProvidesBatteryStatus_Bool => Ok(true),
                Prop_DeviceIsCharging_Bool => Ok(false),
                _ => Err(TrackedProp_UnknownProperty),
            },
            _ => Err(TrackedProp_InvalidDevice),
        }
    }

    pub fn uint64_property(
        &self,
        idx: TrackedDeviceIndex_t,
        prop: ETrackedDeviceProperty,
    ) -> Result<u64, ETrackedPropertyError> {
        match idx {
            0 => match prop {
                Prop_CurrentUniverseId_Uint64 => Ok(2),
                _ => Err(TrackedProp_UnknownProperty),
            },
            1 | 2 => match prop {
                Prop_SupportedButtons_Uint64 => Ok((1_u64 << k_EButton_System)
                    | (1_u64 << k_EButton_ApplicationMenu)
                    | (1_u64 << k_EButton_Grip)
                    | (1_u64 << k_EButton_A)
                    | (1_u64 << k_EButton_Axis0)
                    | (1_u64 << k_EButton_Axis1)
                    | (1_u64 << k_EButton_Axis2)),
                Prop_CurrentUniverseId_Uint64 => Ok(2),
                _ => Err(TrackedProp_UnknownProperty),
            },
            _ => Err(TrackedProp_InvalidDevice),
        }
    }

    pub fn update_input_actions(&self, active_sets: &[VRActiveActionSet_t]) -> EVRInputError {
        let (_, ctrls, _) = self.snapshot_poses(TrackingUniverseStanding);
        let hmd_present = self.feedback.hmd_connected.load(Ordering::Acquire);
        let Ok(mut reg) = self.input.lock() else {
            return VRInputError_InvalidParam;
        };
        let restricted: Vec<(u64, Option<HandSide>)> = active_sets
            .iter()
            .filter(|s| s.ulActionSet != 0)
            .map(|s| {
                (
                    s.ulActionSet,
                    reg.side_for_device_handle(s.ulRestrictedToDevice),
                )
            })
            .collect();
        reg.update_states_with_restricted_sets(&restricted, &ctrls[0], &ctrls[1], hmd_present);
        if log_enabled() && (ctrls[0].connected || ctrls[1].connected) {
            static LAST_GESTURE_LOG_MS: AtomicU64 = AtomicU64::new(0);
            let now_ms = monotonic_now_ns() / 1_000_000;
            let prev = LAST_GESTURE_LOG_MS.load(Ordering::Relaxed);
            if (prev == 0 || now_ms.saturating_sub(prev) >= 1_000)
                && LAST_GESTURE_LOG_MS
                    .compare_exchange(prev, now_ms, Ordering::AcqRel, Ordering::Relaxed)
                    .is_ok()
            {
                let read_dig = |name: &str, b: usize| -> (bool, bool) {
                    reg.get_action_handle(name)
                        .and_then(|h| reg.states.get((h - 1) as usize))
                        .map_or((false, false), |st| {
                            (st.active && st.active_origin[b] != 0, st.curr_digital[b])
                        })
                };
                let (lt_a, lt_v) = read_dig("/actions/global/in/gesture_activator_thumb", 1);
                let (li_a, li_v) = read_dig("/actions/global/in/gesture_activator_index", 1);
                let (lg_a, lg_v) = read_dig("/actions/global/in/gesture_activator_grip", 1);
                let (rt_a, rt_v) = read_dig("/actions/global/in/gesture_activator_thumb", 2);
                let (ri_a, ri_v) = read_dig("/actions/global/in/gesture_activator_index", 2);
                let (rg_a, rg_v) = read_dig("/actions/global/in/gesture_activator_grip", 2);
                eprintln!(
                    "[snail-vrclient] input sets={restricted:?} L(p=0x{:x} t=0x{:x} tr={:.2} gr={:.2} gest=[T:{}/{} I:{}/{} G:{}/{}]) R(p=0x{:x} t=0x{:x} tr={:.2} gr={:.2} gest=[T:{}/{} I:{}/{} G:{}/{}])",
                    ctrls[0].buttons_pressed,
                    ctrls[0].buttons_touched,
                    ctrls[0].trigger,
                    ctrls[0].grip,
                    u8::from(lt_a), u8::from(lt_v),
                    u8::from(li_a), u8::from(li_v),
                    u8::from(lg_a), u8::from(lg_v),
                    ctrls[1].buttons_pressed,
                    ctrls[1].buttons_touched,
                    ctrls[1].trigger,
                    ctrls[1].grip,
                    u8::from(rt_a), u8::from(rt_v),
                    u8::from(ri_a), u8::from(ri_v),
                    u8::from(rg_a), u8::from(rg_v),
                );
            }
        }
        VRInputError_None
    }

    pub fn set_action_manifest(&self, path: &Path) -> EVRInputError {
        let log_enabled = std::env::var_os("SNAILXR_LOG").is_some_and(|v| v != "0");
        let resolved = crate::actions_json::resolve_manifest_path(path);
        let Ok(mut reg) = self.input.lock() else {
            return VRInputError_InvalidParam;
        };
        if let Err(err) = reg.load_manifest_file(&resolved) {
            if log_enabled {
                eprintln!(
                    "[snail-vrclient] SetActionManifestPath FAILED raw={} resolved={}: {err}",
                    path.display(),
                    resolved.display()
                );
            }
            return VRInputError_InvalidParam;
        }
        if log_enabled {
            eprintln!(
                "[snail-vrclient] SetActionManifestPath OK raw={} resolved={} sets={} actions={} bound={}",
                path.display(),
                resolved.display(),
                reg.set_count(),
                reg.action_count(),
                reg.explicit_bound_count()
            );
        }
        self.push_event(VREvent_t {
            eventType: VREvent_Input_BindingsLoaded as u32,
            trackedDeviceIndex: K_TRACKED_DEVICE_INDEX_HMD,
            eventAgeSeconds: 0.0,
            data: VREvent_Data_t::default(),
        });
        VRInputError_None
    }

    /// Attempts once to locate and load SteamVR `actions.json` when game skipped `SetActionManifestPath`.
    pub fn try_autoload_action_manifest(&self) {
        if self.auto_manifest_attempted.swap(true, Ordering::AcqRel) {
            return;
        }
        let log_enabled = std::env::var_os("SNAILXR_LOG").is_some_and(|v| v != "0");
        if let Some(path) = crate::actions_json::discover_action_manifest_path() {
            let err = self.set_action_manifest(&path);
            if log_enabled {
                eprintln!(
                    "[snail-vrclient] auto-discovered action manifest {}: status={err}",
                    path.display()
                );
            }
        } else if log_enabled {
            eprintln!("[snail-vrclient] action manifest auto-discovery found no actions.json");
        }
    }

    /// Periodic 1 Hz HMD + controller pose logger under `SNAILXR_LOG=1`.
    pub fn log_pose_sample_periodic(
        &self,
        source: &str,
        seq: u32,
        origin: ETrackingUniverseOrigin,
        poses: &[TrackedDevicePose_t; 3],
    ) {
        if !std::env::var_os("SNAILXR_LOG").is_some_and(|v| v != "0") {
            return;
        }
        static LAST_LOG_MS: AtomicU64 = AtomicU64::new(0);
        let now_ms = monotonic_now_ns() / 1_000_000;
        let prev = LAST_LOG_MS.load(Ordering::Relaxed);
        if prev != 0 && now_ms.saturating_sub(prev) < 1_000 {
            return;
        }
        if LAST_LOG_MS
            .compare_exchange(prev, now_ms, Ordering::AcqRel, Ordering::Relaxed)
            .is_err()
        {
            return;
        }
        let hmd = poses[0];
        let l = poses[1];
        let r = poses[2];
        eprintln!(
            "[snail-vrclient] {source} pose seq={seq} origin={origin} hmd=(valid={} conn={} res={} pos=[{:.3},{:.3},{:.3}] fwd=[{:.3},{:.3},{:.3}]) L=(valid={} conn={} fwd=[{:.2},{:.2},{:.2}] up=[{:.2},{:.2},{:.2}] rgt=[{:.2},{:.2},{:.2}]) R=(valid={} conn={} fwd=[{:.2},{:.2},{:.2}] up=[{:.2},{:.2},{:.2}] rgt=[{:.2},{:.2},{:.2}])",
            hmd.bPoseIsValid,
            hmd.bDeviceIsConnected,
            hmd.eTrackingResult,
            hmd.mDeviceToAbsoluteTracking.m[0][3],
            hmd.mDeviceToAbsoluteTracking.m[1][3],
            hmd.mDeviceToAbsoluteTracking.m[2][3],
            -hmd.mDeviceToAbsoluteTracking.m[0][2],
            -hmd.mDeviceToAbsoluteTracking.m[1][2],
            -hmd.mDeviceToAbsoluteTracking.m[2][2],
            l.bPoseIsValid,
            l.bDeviceIsConnected,
            -l.mDeviceToAbsoluteTracking.m[0][2],
            -l.mDeviceToAbsoluteTracking.m[1][2],
            -l.mDeviceToAbsoluteTracking.m[2][2],
            l.mDeviceToAbsoluteTracking.m[0][1],
            l.mDeviceToAbsoluteTracking.m[1][1],
            l.mDeviceToAbsoluteTracking.m[2][1],
            l.mDeviceToAbsoluteTracking.m[0][0],
            l.mDeviceToAbsoluteTracking.m[1][0],
            l.mDeviceToAbsoluteTracking.m[2][0],
            r.bPoseIsValid,
            r.bDeviceIsConnected,
            -r.mDeviceToAbsoluteTracking.m[0][2],
            -r.mDeviceToAbsoluteTracking.m[1][2],
            -r.mDeviceToAbsoluteTracking.m[2][2],
            r.mDeviceToAbsoluteTracking.m[0][1],
            r.mDeviceToAbsoluteTracking.m[1][1],
            r.mDeviceToAbsoluteTracking.m[2][1],
            r.mDeviceToAbsoluteTracking.m[0][0],
            r.mDeviceToAbsoluteTracking.m[1][0],
            r.mDeviceToAbsoluteTracking.m[2][0],
        );
    }

    pub fn read_digital_action(
        &self,
        action: VRActionHandle_t,
        restrict_dev: VRInputValueHandle_t,
    ) -> Result<InputDigitalActionData_t, EVRInputError> {
        let reg = self.input.lock().map_err(|_| VRInputError_InvalidHandle)?;
        let idx = action.checked_sub(1).ok_or(VRInputError_InvalidHandle)? as usize;
        let def = reg.actions.get(idx).ok_or(VRInputError_InvalidHandle)?;
        if def.kind != ActionKind::Boolean {
            return Err(VRInputError_WrongType);
        }
        let bucket = match reg.side_for_device_handle(restrict_dev) {
            None => 0,
            Some(HandSide::Left) => 1,
            Some(HandSide::Right) => 2,
        };
        let st = &reg.states[idx];
        let origin = st.active_origin[bucket];
        let active = st.active && origin != 0;
        let curr = if active {
            st.curr_digital[bucket]
        } else {
            false
        };
        let prev = if active {
            st.prev_digital[bucket]
        } else {
            false
        };
        Ok(InputDigitalActionData_t {
            bActive: active,
            activeOrigin: origin,
            bState: curr,
            bChanged: curr != prev,
            fUpdateTime: 0.0,
        })
    }

    pub fn read_analog_action(
        &self,
        action: VRActionHandle_t,
        restrict_dev: VRInputValueHandle_t,
    ) -> Result<InputAnalogActionData_t, EVRInputError> {
        let reg = self.input.lock().map_err(|_| VRInputError_InvalidHandle)?;
        let idx = action.checked_sub(1).ok_or(VRInputError_InvalidHandle)? as usize;
        let def = reg.actions.get(idx).ok_or(VRInputError_InvalidHandle)?;
        if !matches!(
            def.kind,
            ActionKind::Vector1 | ActionKind::Vector2 | ActionKind::Vector3
        ) {
            return Err(VRInputError_WrongType);
        }
        let bucket = match reg.side_for_device_handle(restrict_dev) {
            None => 0,
            Some(HandSide::Left) => 1,
            Some(HandSide::Right) => 2,
        };
        let st = &reg.states[idx];
        let origin = st.active_origin[bucket];
        let active = st.active && origin != 0;
        let c = if active {
            st.curr_analog[bucket]
        } else {
            [0.0; 3]
        };
        let p = if active {
            st.prev_analog[bucket]
        } else {
            [0.0; 3]
        };
        Ok(InputAnalogActionData_t {
            bActive: active,
            activeOrigin: origin,
            x: c[0],
            y: c[1],
            z: c[2],
            deltaX: c[0] - p[0],
            deltaY: c[1] - p[1],
            deltaZ: c[2] - p[2],
            fUpdateTime: 0.0,
        })
    }

    pub fn read_pose_action(
        &self,
        action: VRActionHandle_t,
        origin: ETrackingUniverseOrigin,
        restrict_dev: VRInputValueHandle_t,
    ) -> Result<InputPoseActionData_t, EVRInputError> {
        let reg = self.input.lock().map_err(|_| VRInputError_InvalidHandle)?;
        let idx = action.checked_sub(1).ok_or(VRInputError_InvalidHandle)? as usize;
        let def = reg.actions.get(idx).ok_or(VRInputError_InvalidHandle)?;
        if !matches!(def.kind, ActionKind::Pose | ActionKind::Skeleton) {
            return Err(VRInputError_WrongType);
        }
        let restrict_side = reg.side_for_device_handle(restrict_dev);
        let chosen = def
            .bindings
            .iter()
            .find_map(|&(orig, src)| match src {
                crate::actions_json::TouchPlusSource::PoseRaw(side)
                | crate::actions_json::TouchPlusSource::Skeleton(side)
                    if restrict_side.is_none() || restrict_side == Some(side) =>
                {
                    Some((orig, side))
                }
                _ => None,
            })
            .or_else(|| {
                let fallback_side = restrict_side.unwrap_or_else(|| {
                    if def.name.to_ascii_lowercase().contains("right") {
                        HandSide::Right
                    } else {
                        HandSide::Left
                    }
                });
                Some((0, fallback_side))
            });
        let st_active = reg.states[idx].active;
        let action_name = if log_enabled() {
            Some(def.name.clone())
        } else {
            None
        };
        drop(reg);

        let (poses, _, _seq) = self.snapshot_poses(origin);
        let Some((orig_handle, side)) = chosen else {
            return Ok(InputPoseActionData_t::default());
        };
        let pose = match side {
            HandSide::Left => poses[1],
            HandSide::Right => poses[2],
        };
        if let Some(name) = action_name {
            static LOG_COUNT: AtomicU32 = AtomicU32::new(0);
            if LOG_COUNT.fetch_add(1, Ordering::Relaxed) < 6 {
                eprintln!(
                    "[snail-vrclient] read_pose_action action={action} name={name:?} origin={origin} restrict_dev={restrict_dev} side={side:?} active={}",
                    st_active && pose.bDeviceIsConnected
                );
            }
        }
        Ok(InputPoseActionData_t {
            bActive: st_active && pose.bDeviceIsConnected,
            activeOrigin: orig_handle,
            pose,
        })
    }

    pub fn trigger_input_haptic(
        &self,
        action: VRActionHandle_t,
        start_s: f32,
        dur_s: f32,
        freq_hz: f32,
        amp: f32,
        restrict_dev: VRInputValueHandle_t,
    ) -> EVRInputError {
        let targets = {
            let Ok(reg) = self.input.lock() else {
                return VRInputError_InvalidHandle;
            };
            let t = reg.haptic_targets(action, restrict_dev);
            if t.is_empty() {
                return VRInputError_InvalidHandle;
            }
            t
        };
        for side in targets {
            let ctrl = match side {
                HandSide::Left => 0,
                HandSide::Right => 1,
            };
            self.send_haptic(ctrl, start_s, dur_s, freq_hz, amp);
        }
        VRInputError_None
    }

    pub fn settings_set_bool(&self, sec: &str, key: &str, v: bool) {
        if let Ok(mut s) = self.settings.lock() {
            s.bools.insert((sec.to_owned(), key.to_owned()), v);
        }
    }
    pub fn settings_get_bool(&self, sec: &str, key: &str) -> Result<bool, EVRSettingsError> {
        let s = self
            .settings
            .lock()
            .map_err(|_| VRSettingsError_ReadFailed)?;
        s.bools
            .get(&(sec.to_owned(), key.to_owned()))
            .copied()
            .ok_or(VRSettingsError_UnsetSettingHasNoDefault)
    }
    pub fn settings_set_int32(&self, sec: &str, key: &str, v: i32) {
        if let Ok(mut s) = self.settings.lock() {
            s.ints.insert((sec.to_owned(), key.to_owned()), v);
        }
    }
    pub fn settings_get_int32(&self, sec: &str, key: &str) -> Result<i32, EVRSettingsError> {
        let s = self
            .settings
            .lock()
            .map_err(|_| VRSettingsError_ReadFailed)?;
        s.ints
            .get(&(sec.to_owned(), key.to_owned()))
            .copied()
            .ok_or(VRSettingsError_UnsetSettingHasNoDefault)
    }
    pub fn settings_set_float(&self, sec: &str, key: &str, v: f32) {
        if let Ok(mut s) = self.settings.lock() {
            s.floats.insert((sec.to_owned(), key.to_owned()), v);
        }
    }
    pub fn settings_get_float(&self, sec: &str, key: &str) -> Result<f32, EVRSettingsError> {
        let s = self
            .settings
            .lock()
            .map_err(|_| VRSettingsError_ReadFailed)?;
        s.floats
            .get(&(sec.to_owned(), key.to_owned()))
            .copied()
            .ok_or(VRSettingsError_UnsetSettingHasNoDefault)
    }
    pub fn settings_set_string(&self, sec: &str, key: &str, v: &str) {
        if let Ok(mut s) = self.settings.lock() {
            s.strings
                .insert((sec.to_owned(), key.to_owned()), v.to_owned());
        }
    }
    pub fn settings_get_string(&self, sec: &str, key: &str) -> Result<String, EVRSettingsError> {
        let s = self
            .settings
            .lock()
            .map_err(|_| VRSettingsError_ReadFailed)?;
        s.strings
            .get(&(sec.to_owned(), key.to_owned()))
            .cloned()
            .ok_or(VRSettingsError_UnsetSettingHasNoDefault)
    }

    pub fn skeletal_hand_for_action(
        &self,
        action: VRActionHandle_t,
    ) -> Result<(crate::actions_json::HandSide, u64, bool), EVRInputError> {
        let reg = self.input.lock().map_err(|_| VRInputError_InvalidHandle)?;
        reg.skeletal_binding_info(action)
    }

    pub fn read_skeletal_action(
        &self,
        action: VRActionHandle_t,
    ) -> Result<InputSkeletalActionData_t, EVRInputError> {
        static LOGGED: AtomicBool = AtomicBool::new(false);
        let (side, origin, set_active) = self.skeletal_hand_for_action(action)?;
        let (_, ctrls, _) = self.snapshot_poses(TrackingUniverseStanding);
        let ctrl = match side {
            crate::actions_json::HandSide::Left => &ctrls[0],
            crate::actions_json::HandSide::Right => &ctrls[1],
        };
        if !LOGGED.load(Ordering::Relaxed) && log_enabled() && !LOGGED.swap(true, Ordering::Relaxed)
        {
            eprintln!(
                "[snail-vrclient] first GetSkeletalActionData side={side:?} active={}",
                set_active && ctrl.connected
            );
        }
        Ok(InputSkeletalActionData_t {
            bActive: set_active && ctrl.connected,
            activeOrigin: origin,
        })
    }

    pub fn read_skeletal_summary(
        &self,
        action: VRActionHandle_t,
    ) -> Result<VRSkeletalSummaryData_t, EVRInputError> {
        static LOGGED: AtomicBool = AtomicBool::new(false);
        let (side, _, _) = self.skeletal_hand_for_action(action)?;
        let (_, ctrls, _) = self.snapshot_poses(TrackingUniverseStanding);
        let ctrl = match side {
            crate::actions_json::HandSide::Left => &ctrls[0],
            crate::actions_json::HandSide::Right => &ctrls[1],
        };
        let summary = crate::actions_json::compute_skeletal_summary(ctrl);
        if !LOGGED.load(Ordering::Relaxed) && log_enabled() && !LOGGED.swap(true, Ordering::Relaxed)
        {
            eprintln!(
                "[snail-vrclient] first GetSkeletalSummaryData side={side:?} curls={:?}",
                summary.flFingerCurl
            );
        }
        Ok(summary)
    }

    pub fn read_skeletal_bone_data(
        &self,
        action: VRActionHandle_t,
        space: EVRSkeletalTransformSpace,
        out: &mut [VRBoneTransform_t],
    ) -> Result<(), EVRInputError> {
        static LOGGED: AtomicBool = AtomicBool::new(false);
        if out.len() < crate::actions_json::SKELETON_BONE_COUNT {
            return Err(VRInputError_BufferTooSmall);
        }
        let summary = self.read_skeletal_summary(action)?;
        let (side, _, _) = self.skeletal_hand_for_action(action)?;
        if !LOGGED.load(Ordering::Relaxed) && log_enabled() && !LOGGED.swap(true, Ordering::Relaxed)
        {
            eprintln!("[snail-vrclient] first GetSkeletalBoneData side={side:?} space={space}");
        }
        let bones =
            crate::hand_skeleton::build_hand_skeleton_bones(side, summary.flFingerCurl, space);
        out[..crate::actions_json::SKELETON_BONE_COUNT].copy_from_slice(&bones);
        Ok(())
    }

    pub fn read_skeletal_reference_transforms(
        &self,
        action: VRActionHandle_t,
        space: EVRSkeletalTransformSpace,
        ref_pose: EVRSkeletalReferencePose,
        out: &mut [VRBoneTransform_t],
    ) -> Result<(), EVRInputError> {
        if out.len() < crate::actions_json::SKELETON_BONE_COUNT {
            return Err(VRInputError_BufferTooSmall);
        }
        let (side, _, _) = self.skeletal_hand_for_action(action)?;
        let curls = match ref_pose {
            VRSkeletalReferencePose_OpenHand => [0.0; 5],
            VRSkeletalReferencePose_Fist => [1.0; 5],
            _ => [0.2, 0.35, 0.5, 0.5, 0.5],
        };
        let bones = crate::hand_skeleton::build_hand_skeleton_bones(side, curls, space);
        out[..crate::actions_json::SKELETON_BONE_COUNT].copy_from_slice(&bones);
        Ok(())
    }

    fn enqueue_frame_item(&self, item: FrameWorkItem) {
        if let Ok(w) = self.workers.lock() {
            if let Some(workers) = w.as_ref() {
                workers.enqueue_frame(item);
            }
        }
    }

    fn export_aux_vulkan_texture(
        &self,
        owner_key: u64,
        tex: &VRVulkanTextureData_t,
    ) -> Result<u64, String> {
        let log = std::env::var_os("SNAILXR_LOG").is_some_and(|v| v != "0");
        if tex.m_nImage == 0 || tex.m_pDevice.is_null() || tex.m_pQueue.is_null() {
            return Err("null Vulkan handle in aux Texture_t".into());
        }
        let outcome = {
            let mut comp = self
                .compositor
                .lock()
                .map_err(|_| "compositor lock poisoned".to_string())?;
            let need_new = !comp
                .vk_bridge
                .as_ref()
                .is_some_and(|b| b.matches_device(tex));
            if need_new {
                comp.vk_bridge = Some(VulkanExportBridge::for_texture(tex)?);
            }
            comp.vk_bridge
                .as_mut()
                .ok_or_else(|| "missing vk_bridge".to_string())?
                .submit_aux_copy(owner_key, tex, 0)?
        };
        if log {
            eprintln!(
                "[snail-vrclient] exported aux Vulkan texture owner={owner_key} image_id={} size={}x{}",
                outcome.image_id, tex.m_nWidth, tex.m_nHeight
            );
        }
        if let Ok(w) = self.workers.lock() {
            if let Some(workers) = w.as_ref() {
                for unreg in outcome.unregisters {
                    workers.enqueue_frame(FrameWorkItem::UnregisterImage(unreg));
                }
                if let Some((msg, dmabuf_fd)) = outcome.register {
                    workers.enqueue_frame(FrameWorkItem::RegisterImage { msg, dmabuf_fd });
                }
            }
        }
        Ok(outcome.image_id)
    }

    fn release_aux_export(&self, owner_key: u64, image_id: Option<u64>) {
        let mut unreg = None;
        if let Ok(mut comp) = self.compositor.lock() {
            if let Some(bridge) = comp.vk_bridge.as_mut() {
                unreg = bridge.clear_aux_owner(owner_key);
            }
        }
        if let Some(msg) = unreg {
            self.enqueue_frame_item(FrameWorkItem::UnregisterImage(msg));
        } else if let Some(id) = image_id.filter(|&id| id != 0) {
            self.enqueue_frame_item(FrameWorkItem::UnregisterImage(UnregisterImageMsg {
                image_id: id,
            }));
        }
    }

    fn push_visuals_now(&self) {
        let msg = self
            .feedback
            .visuals
            .lock()
            .ok()
            .and_then(|mut v| v.poll_update(true));
        if let Some(msg) = msg {
            self.enqueue_frame_item(FrameWorkItem::CompositorVisuals(msg));
        }
    }

    pub fn fade_to_color(&self, seconds: f32, r: f32, g: f32, b: f32, a: f32, background: bool) {
        if let Ok(mut v) = self.feedback.visuals.lock() {
            let ramp = if background {
                &mut v.bg_fade
            } else {
                &mut v.scene_fade
            };
            ramp.set_target([r, g, b, a], seconds);
        }
        self.push_visuals_now();
    }

    pub fn current_fade_color(&self, background: bool) -> HmdColor_t {
        let rgba = self
            .feedback
            .visuals
            .lock()
            .map(|v| {
                if background {
                    v.bg_fade.eval()
                } else {
                    v.scene_fade.eval()
                }
            })
            .unwrap_or([0.0; 4]);
        HmdColor_t {
            r: rgba[0],
            g: rgba[1],
            b: rgba[2],
            a: rgba[3],
        }
    }

    pub fn fade_grid(&self, seconds: f32, fade_in: bool) {
        let alpha = if fade_in { 1.0 } else { 0.0 };
        if let Ok(mut v) = self.feedback.visuals.lock() {
            v.grid_fade.set_target([alpha, 0.0, 0.0, 0.0], seconds);
        }
        self.push_visuals_now();
    }

    pub fn current_grid_alpha(&self) -> f32 {
        self.feedback
            .visuals
            .lock()
            .map(|v| v.grid_fade.eval()[0].clamp(0.0, 1.0))
            .unwrap_or(0.0)
    }

    pub fn suspend_rendering(&self, suspend: bool) {
        if let Ok(mut v) = self.feedback.visuals.lock() {
            v.rendering_suspended = suspend;
        }
        self.push_visuals_now();
    }

    pub fn is_rendering_suspended(&self) -> bool {
        self.feedback
            .visuals
            .lock()
            .map(|v| v.rendering_suspended)
            .unwrap_or(false)
    }

    pub fn set_skybox_override(&self, textures: &[Texture_t]) -> EVRCompositorError {
        if !matches!(textures.len(), 1 | 2 | 6) {
            return VRCompositorError_InvalidTexture;
        }
        let mut ids = [0_u64; 6];
        for (idx, tex) in textures.iter().enumerate() {
            if tex.eType != TextureType_Vulkan || tex.handle.is_null() {
                return VRCompositorError_TextureUsesUnsupportedFormat;
            }
            // SAFETY: caller certified `TextureType_Vulkan` points to live `VRVulkanTextureData_t`.
            let vk_tex = unsafe { &*(tex.handle.cast::<VRVulkanTextureData_t>()) };
            match self.export_aux_vulkan_texture(AUX_OWNER_SKYBOX_BASE + idx as u64, vk_tex) {
                Ok(id) => ids[idx] = id,
                Err(_) => return VRCompositorError_InvalidTexture,
            }
        }
        if let Ok(mut v) = self.feedback.visuals.lock() {
            v.skybox_count = textures.len() as u8;
            v.skybox_image_ids = ids;
        }
        self.push_visuals_now();
        VRCompositorError_None
    }

    pub fn clear_skybox_override(&self) {
        let prev_count = if let Ok(mut v) = self.feedback.visuals.lock() {
            let count = v.skybox_count;
            v.skybox_count = 0;
            v.skybox_image_ids = [0; 6];
            count
        } else {
            0
        };
        self.push_visuals_now();
        for idx in 0..usize::from(prev_count) {
            self.release_aux_export(AUX_OWNER_SKYBOX_BASE + idx as u64, None);
        }
    }

    pub fn sync_overlays_to_ipc(&self) {
        let layers = {
            let Ok(store) = self.overlays.lock() else {
                return;
            };
            store.active_layer_messages()
        };
        let to_send = {
            let Ok(mut last) = self.last_sent_overlays.lock() else {
                return;
            };
            let mut out = Vec::new();
            for (idx, &layer) in layers.iter().enumerate() {
                if last[idx] != Some(layer) {
                    last[idx] = Some(layer);
                    out.push(layer);
                }
            }
            out
        };
        for layer in to_send {
            self.enqueue_frame_item(FrameWorkItem::OverlayLayer(layer));
        }
    }

    pub fn set_overlay_texture(
        &self,
        handle: VROverlayHandle_t,
        tex: &Texture_t,
    ) -> EVROverlayError {
        {
            let Ok(store) = self.overlays.lock() else {
                return VROverlayError_InvalidHandle;
            };
            if store.get(handle).is_err() {
                return VROverlayError_InvalidHandle;
            }
        }
        if tex.eType != TextureType_Vulkan || tex.handle.is_null() {
            return VROverlayError_InvalidTexture;
        }
        // SAFETY: `TextureType_Vulkan` handle points to live `VRVulkanTextureData_t`.
        let vk_tex = unsafe { &*(tex.handle.cast::<VRVulkanTextureData_t>()) };
        let Ok(image_id) = self.export_aux_vulkan_texture(AUX_OWNER_OVERLAY_BASE + handle, vk_tex)
        else {
            return VROverlayError_InvalidTexture;
        };
        {
            let Ok(mut store) = self.overlays.lock() else {
                return VROverlayError_InvalidHandle;
            };
            let Ok(ov) = store.get_mut(handle) else {
                return VROverlayError_InvalidHandle;
            };
            ov.image_id = Some(image_id);
            ov.tex_width = vk_tex.m_nWidth;
            ov.tex_height = vk_tex.m_nHeight;
            ov.api_type = TextureType_Vulkan;
            ov.native_vulkan = Some(SavedVulkanTex::from_abi(vk_tex));
        }
        self.sync_overlays_to_ipc();
        VROverlayError_None
    }

    pub fn set_overlay_raw_rgba(
        &self,
        handle: VROverlayHandle_t,
        width: u32,
        height: u32,
        rgba: &[u8],
    ) -> EVROverlayError {
        let Some(expected) = (width as usize)
            .checked_mul(height as usize)
            .and_then(|px| px.checked_mul(4))
        else {
            return VROverlayError_InvalidParameter;
        };
        if width == 0 || height == 0 || rgba.len() != expected {
            return VROverlayError_InvalidParameter;
        }
        let Ok(rgba_fd) = create_raw_rgba_memfd(rgba) else {
            return VROverlayError_InvalidParameter;
        };
        let (old_id, new_id) = {
            let Ok(mut store) = self.overlays.lock() else {
                return VROverlayError_InvalidHandle;
            };
            let new_id = store.alloc_raw_image_id();
            let Ok(ov) = store.get_mut(handle) else {
                return VROverlayError_InvalidHandle;
            };
            let old = ov.image_id;
            ov.image_id = Some(new_id);
            ov.tex_width = width;
            ov.tex_height = height;
            ov.api_type = TextureType_Invalid;
            ov.native_vulkan = None;
            (old, new_id)
        };
        self.enqueue_frame_item(FrameWorkItem::UploadRawImage {
            msg: UploadRawImageMsg {
                image_id: new_id,
                width,
                height,
                mem_size: rgba.len() as u64,
            },
            rgba_fd,
        });
        if old_id.is_some() {
            self.release_aux_export(AUX_OWNER_OVERLAY_BASE + handle, old_id);
        }
        self.sync_overlays_to_ipc();
        VROverlayError_None
    }

    pub fn set_overlay_from_file(&self, handle: VROverlayHandle_t, path: &Path) -> EVROverlayError {
        if let Ok(store) = self.overlays.lock() {
            if store.get(handle).is_err() {
                return VROverlayError_InvalidHandle;
            }
        }
        let (w, h, rgba) = match load_overlay_image_rgba(path) {
            Ok(img) => img,
            Err(e) => return e,
        };
        self.set_overlay_raw_rgba(handle, w, h, &rgba)
    }

    pub fn clear_overlay_texture(&self, handle: VROverlayHandle_t) -> EVROverlayError {
        let old_id = {
            let Ok(mut store) = self.overlays.lock() else {
                return VROverlayError_InvalidHandle;
            };
            let Ok(ov) = store.get_mut(handle) else {
                return VROverlayError_InvalidHandle;
            };
            ov.tex_width = 0;
            ov.tex_height = 0;
            ov.native_vulkan = None;
            ov.image_id.take()
        };
        self.release_aux_export(AUX_OWNER_OVERLAY_BASE + handle, old_id);
        self.sync_overlays_to_ipc();
        VROverlayError_None
    }

    pub fn destroy_overlay(&self, handle: VROverlayHandle_t) -> EVROverlayError {
        let removed_id = {
            let Ok(mut store) = self.overlays.lock() else {
                return VROverlayError_InvalidHandle;
            };
            match store.destroy(handle) {
                Ok(id) => id,
                Err(e) => return e,
            }
        };
        if removed_id.is_some() {
            self.release_aux_export(AUX_OWNER_OVERLAY_BASE + handle, removed_id);
        }
        self.sync_overlays_to_ipc();
        VROverlayError_None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn valid_pose(x: f32, y: f32, z: f32) -> TrackedDevicePose_t {
        let mut pose = sample_to_tracked_pose(None, true, 0.0);
        pose.bPoseIsValid = true;
        pose.mDeviceToAbsoluteTracking.m[0][3] = x;
        pose.mDeviceToAbsoluteTracking.m[1][3] = y;
        pose.mDeviceToAbsoluteTracking.m[2][3] = z;
        pose
    }

    fn left_ctrl(pos: [f32; 3], pressed: u64) -> TouchPlusControllerState {
        let mut c = TouchPlusControllerState::DISCONNECTED;
        c.connected = true;
        c.sample.pose.position = pos;
        c.sample.validity.position = PoseComponentState::Tracked;
        c.buttons_pressed = pressed;
        c.buttons_touched = pressed;
        c
    }

    fn translation(p: &TrackedDevicePose_t) -> [f32; 3] {
        let m = &p.mDeviceToAbsoluteTracking.m;
        [m[0][3], m[1][3], m[2][3]]
    }

    #[test]
    fn space_drag_translates_head_and_both_controllers_and_hides_its_bits() {
        let key = Some((snail_core::SessionId::new(7), 1));
        let hold = touch_plus_buttons::SPACE_DRAG_HOLD | touch_plus_buttons::MENU;
        let mut drag = SpaceDrag::default();
        let right = TouchPlusControllerState::DISCONNECTED;

        let mut run = |pos: [f32; 3], pressed: u64| {
            let (mut h, mut l, mut r) = (
                valid_pose(0.0, 1.6, 0.0),
                valid_pose(-0.2, 1.2, -0.3),
                valid_pose(0.2, 1.2, -0.3),
            );
            let ctrls = apply_space_drag(
                &mut drag,
                key,
                [&mut h, &mut l, &mut r],
                [left_ctrl(pos, pressed), right],
            );
            (h, l, r, ctrls)
        };

        // Anchor frame: no jump, bits already hidden.
        let (h, _, _, ctrls) = run([0.0, 1.0, 0.0], hold);
        assert_eq!(translation(&h), [0.0, 1.6, 0.0]);
        assert_eq!(ctrls[0].buttons_pressed, touch_plus_buttons::MENU);
        assert_eq!(ctrls[0].buttons_touched, touch_plus_buttons::MENU);

        // Hand pulls 0.5 m towards +x: everything moves 0.5 m towards -x.
        let (h, l, r, _) = run([0.5, 1.0, 0.0], hold);
        assert_eq!(translation(&h), [-0.5, 1.6, 0.0]);
        assert_eq!(translation(&l), [-0.7, 1.2, -0.3]);
        assert_eq!(translation(&r), [-0.3, 1.2, -0.3]);

        // Reset edge: back to the raw poses, and the bit is hidden as well.
        let (h, l, _, ctrls) = run([0.5, 1.0, 0.0], touch_plus_buttons::SPACE_DRAG_RESET);
        assert_eq!(translation(&h), [0.0, 1.6, 0.0]);
        assert_eq!(translation(&l), [-0.2, 1.2, -0.3]);
        assert_eq!(ctrls[0].buttons_pressed, 0);
    }

    #[test]
    fn space_drag_leaves_invalid_poses_alone() {
        let mut drag = SpaceDrag::default();
        let mut head = sample_to_tracked_pose(None, true, 0.0);
        let (mut l, mut r) = (head, head);
        let hold = touch_plus_buttons::SPACE_DRAG_HOLD;
        for x in [0.0, 1.0] {
            apply_space_drag(
                &mut drag,
                None,
                [&mut head, &mut l, &mut r],
                [
                    left_ctrl([x, 0.0, 0.0], hold),
                    TouchPlusControllerState::DISCONNECTED,
                ],
            );
        }
        assert_ne!(drag.offset(), [0.0; 3]);
        assert_eq!(translation(&head), [0.0; 3]);
        assert!(!head.bPoseIsValid);
    }

    #[test]
    fn space_drag_ignores_untracked_or_held_left_controller_positions() {
        let key = Some((snail_core::SessionId::new(7), 1));
        let hold = touch_plus_buttons::SPACE_DRAG_HOLD;
        let mut drag = SpaceDrag::default();
        let right = TouchPlusControllerState::DISCONNECTED;
        let mut extrapolated_left = left_ctrl([0.0, 1.0, 0.0], hold);
        extrapolated_left.sample.validity.position = PoseComponentState::Valid;

        for x in [0.0, 0.5, 1.0] {
            extrapolated_left.sample.pose.position = [x, 1.0, 0.0];
            let (mut h, mut l, mut r) = (
                valid_pose(0.0, 1.6, 0.0),
                valid_pose(-0.2, 1.2, -0.3),
                valid_pose(0.2, 1.2, -0.3),
            );
            apply_space_drag(
                &mut drag,
                key,
                [&mut h, &mut l, &mut r],
                [extrapolated_left, right],
            );
            assert_eq!(drag.offset(), [0.0; 3]);
            assert_eq!(translation(&h), [0.0, 1.6, 0.0]);
        }
    }

    #[test]
    fn pose_action_accepts_skeleton_actions_without_wrong_type() {
        let state = VrClientState::new(VRApplication_Scene);
        let manifest = r#"{
            "action_sets": [{"name": "/actions/Global", "usage": "single"}],
            "actions": [
                {"name": "/actions/Global/in/SkeletonLeftHand", "type": "skeleton"},
                {"name": "/actions/Global/in/SkeletonRightHand", "type": "skeleton"},
                {"name": "/actions/Global/in/HeadsetOnHead", "type": "boolean"}
            ]
        }"#;
        let (skel_l, skel_r, head_on) = {
            let mut reg = state.input.lock().unwrap();
            reg.load_manifest_str(manifest, None).unwrap();
            (
                reg.get_action_handle("/actions/Global/in/SkeletonLeftHand")
                    .unwrap(),
                reg.get_action_handle("/actions/Global/in/SkeletonRightHand")
                    .unwrap(),
                reg.get_action_handle("/actions/Global/in/HeadsetOnHead")
                    .unwrap(),
            )
        };
        assert_eq!(state.update_input_actions(&[]), VRInputError_None);
        assert!(state
            .read_pose_action(skel_l, TrackingUniverseStanding, 0)
            .is_ok());
        assert!(state
            .read_pose_action(skel_r, TrackingUniverseStanding, 0)
            .is_ok());
        assert!(matches!(
            state.read_pose_action(head_on, TrackingUniverseStanding, 0),
            Err(VRInputError_WrongType)
        ));
        let prox = state.read_digital_action(head_on, 0).unwrap();
        assert!(prox.bActive);
        assert!(prox.bState);
        state.shutdown();
    }

    #[test]
    fn grace_helpers_neutralize_inputs_and_zero_velocities() {
        let mut ctrl = TouchPlusControllerState::DISCONNECTED;
        ctrl.connected = true;
        ctrl.sample.pose.position = [0.2, 1.1, -0.3];
        ctrl.buttons_pressed = touch_plus_buttons::A;
        ctrl.buttons_touched = touch_plus_buttons::TRIGGER_CLICK;
        ctrl.trigger = 0.9;
        ctrl.grip = 0.8;
        ctrl.thumbstick = [0.5, -0.7];

        let neutral = neutralize_controller_inputs(ctrl);
        assert!(neutral.connected);
        assert_eq!(neutral.sample.pose.position, [0.2, 1.1, -0.3]);
        assert_eq!(neutral.buttons_pressed, 0);
        assert_eq!(neutral.buttons_touched, 0);
        assert_eq!(neutral.trigger, 0.0);
        assert_eq!(neutral.grip, 0.0);
        assert_eq!(neutral.thumbstick, [0.0, 0.0]);

        let mut pose = TrackedDevicePose_t::default();
        pose.vVelocity.v = [1.0, 2.0, 3.0];
        pose.vAngularVelocity.v = [-0.5, 0.5, 1.5];
        let zeroed = zero_velocities(pose);
        assert_eq!(zeroed.vVelocity.v, [0.0; 3]);
        assert_eq!(zeroed.vAngularVelocity.v, [0.0; 3]);
    }

    #[test]
    fn ctrl_cal_parser_handles_trims_rejects_malformed_offsets_and_ignores_legacy() {
        assert_eq!(
            parse_offset_xyz("0.01, -0.02, 0.03"),
            Some([0.01, -0.02, 0.03])
        );
        assert_eq!(parse_offset_xyz("0.01, bad, 0.02, 0.03"), None);
        assert_eq!(parse_offset_xyz("0.01, 0.02"), None);
        assert_eq!(parse_offset_xyz("0.30, 0.0, 0.0"), None);
        assert_eq!(parse_offset_xyz("NaN, 0.0, 0.0"), None);

        let (trim, offset) = parse_ctrl_cal_contents(
            "\
            # debug trim
            trim_pitch = -2.5 # degrees
            trim_yaw = 1.25
            trim_roll = -0.5
            trim_offset = 0.01, -0.02, 0.03
            pitch = -20.6
            wrist_pitch = -39.4
            ",
        );
        assert_eq!(trim, [-2.5, 1.25, -0.5]);
        assert_eq!(offset, [0.01, -0.02, 0.03]);

        // Legacy-only or empty files keep exact zero trim.
        assert_eq!(
            parse_ctrl_cal_contents("pitch = -20.6\noffset = 0, -0.01, -0.09\n"),
            ([0.0; 3], [0.0; 3])
        );
        assert_eq!(parse_ctrl_cal_contents(""), ([0.0; 3], [0.0; 3]));
    }
}
