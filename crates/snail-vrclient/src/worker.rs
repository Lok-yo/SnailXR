//! Nonblocking background IPC workers for Canal A (`PoseV2Client`) and Canal B (`FrameIpcClient`).
//! OpenVR callbacks only read atomics / `try_lock` cached state and enqueue via `try_send`.

use std::collections::VecDeque;
use std::os::fd::OwnedFd;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicU64, AtomicU8, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use snail_local_ipc::{
    CompositorVisualsMsg, FrameIpcClient, HapticPulseCmd, OverlayLayerMsg, PoseCursor,
    PoseReplyState, PoseV2Client, PoseV2Reply, RegisterImageMsg, ServerFrameFeedbackMsg,
    SubmitEyeMsg, UnregisterImageMsg, UploadRawImageMsg,
};
use snail_runtime::{DynamicRenderTargetSink, RenderTargetGeometry, RenderTimingFeedback};

use crate::abi::{
    VREvent_Data_t, VREvent_SteamVRSectionSettingChanged, VREvent_TrackedDeviceActivated,
    VREvent_TrackedDeviceDeactivated, VREvent_TrackedDeviceUserInteractionStarted, VREvent_t,
    K_TRACKED_DEVICE_INDEX_HMD,
};

const MAX_HAPTIC_QUEUE: usize = 16;
const MAX_FRAME_QUEUE: usize = 24;
pub(crate) const MAX_EVENT_QUEUE: usize = 64;

pub(crate) fn push_event_bounded(events: &Mutex<VecDeque<VREvent_t>>, evt: VREvent_t) {
    if let Ok(mut q) = events.lock() {
        if q.len() >= MAX_EVENT_QUEUE {
            q.pop_front();
        }
        q.push_back(evt);
    }
}

pub(crate) fn push_section_setting_changed(events: &Mutex<VecDeque<VREvent_t>>) {
    push_event_bounded(
        events,
        VREvent_t {
            eventType: VREvent_SteamVRSectionSettingChanged as u32,
            trackedDeviceIndex: K_TRACKED_DEVICE_INDEX_HMD,
            eventAgeSeconds: 0.0,
            data: VREvent_Data_t::default(),
        },
    );
}

#[derive(Clone, Copy, Debug)]
pub struct FadeRamp {
    pub start_rgba: [f32; 4],
    pub target_rgba: [f32; 4],
    pub started_at: Instant,
    pub duration_s: f32,
}

impl Default for FadeRamp {
    fn default() -> Self {
        Self {
            start_rgba: [0.0; 4],
            target_rgba: [0.0; 4],
            started_at: Instant::now(),
            duration_s: 0.0,
        }
    }
}

impl FadeRamp {
    pub fn eval(self) -> [f32; 4] {
        if self.duration_s <= 0.0001 {
            return self.target_rgba;
        }
        let t = (self.started_at.elapsed().as_secs_f32() / self.duration_s).clamp(0.0, 1.0);
        std::array::from_fn(|i| self.start_rgba[i] + (self.target_rgba[i] - self.start_rgba[i]) * t)
    }

    pub fn set_target(&mut self, target: [f32; 4], seconds: f32) {
        self.start_rgba = self.eval();
        self.target_rgba = target.map(|c| {
            if c.is_finite() {
                c.clamp(0.0, 1.0)
            } else {
                0.0
            }
        });
        self.started_at = Instant::now();
        self.duration_s = if seconds.is_finite() {
            seconds.max(0.0)
        } else {
            0.0
        };
    }

    pub fn is_animating(self) -> bool {
        self.duration_s > 0.0001 && self.started_at.elapsed().as_secs_f32() < self.duration_s
    }
}

#[derive(Default)]
pub struct CompositorVisualSync {
    pub scene_fade: FadeRamp,
    pub bg_fade: FadeRamp,
    pub grid_fade: FadeRamp,
    pub skybox_count: u8,
    pub skybox_image_ids: [u64; 6],
    pub rendering_suspended: bool,
    last_sent: Option<CompositorVisualsMsg>,
    last_sent_at: Option<Instant>,
}

impl CompositorVisualSync {
    pub fn snapshot_msg(&self) -> CompositorVisualsMsg {
        CompositorVisualsMsg {
            skybox_count: self.skybox_count,
            rendering_suspended: self.rendering_suspended,
            scene_fade_rgba: self.scene_fade.eval(),
            bg_fade_rgba: self.bg_fade.eval(),
            grid_alpha: self.grid_fade.eval()[0].clamp(0.0, 1.0),
            skybox_image_ids: self.skybox_image_ids,
        }
    }

    pub fn poll_update(&mut self, force: bool) -> Option<CompositorVisualsMsg> {
        let msg = self.snapshot_msg();
        let animating = self.scene_fade.is_animating()
            || self.bg_fade.is_animating()
            || self.grid_fade.is_animating();
        let interval_ok = self
            .last_sent_at
            .is_none_or(|t| t.elapsed() >= Duration::from_millis(16));
        if force || self.last_sent != Some(msg) && (!animating || interval_ok) {
            self.last_sent = Some(msg);
            self.last_sent_at = Some(Instant::now());
            return Some(msg);
        }
        None
    }
}

/// Live atomics updated immediately on `ServerFrameFeedbackMsg` and read by `GetRecommendedRenderTargetSize`.
pub struct SharedRuntimeFeedback {
    pub base_eye_width: AtomicU32,
    pub base_eye_height: AtomicU32,
    pub eye_width: AtomicU32,
    pub eye_height: AtomicU32,
    pub sharpness_mille: AtomicU32,
    pub mip_lod_bias_mille: AtomicI32,
    pub refresh_millihz: AtomicU32,
    /// SSW pacing from the server: `WaitGetPoses` runs at refresh / this
    /// (1 = full rate, 2 = `locked_half`, RFC-0007 §4).
    pub pace_divisor: AtomicU8,
    pub config_revision: AtomicU32,
    pub hmd_connected: AtomicBool,
    pub session_active: AtomicBool,
    pub dropped_late_frames: AtomicU64,
    pub last_render_work_ns: AtomicU64,
    pub last_deadline_missed: AtomicBool,
    pub ipd_milli_tenths: AtomicU32, // 630 = 63.0 mm (0.063 m)
    pub visuals: Mutex<CompositorVisualSync>,
}

impl Default for SharedRuntimeFeedback {
    fn default() -> Self {
        let w = env_u32("SNAILXR_EYE_WIDTH", 1440).max(64);
        let h = env_u32("SNAILXR_EYE_HEIGHT", 1584).max(64);
        let hz = env_u32("SNAILXR_REFRESH_MILLIHZ", 90_000).clamp(60_000, 120_000);
        Self {
            base_eye_width: AtomicU32::new(w),
            base_eye_height: AtomicU32::new(h),
            eye_width: AtomicU32::new(w),
            eye_height: AtomicU32::new(h),
            sharpness_mille: AtomicU32::new(0),
            mip_lod_bias_mille: AtomicI32::new(0),
            refresh_millihz: AtomicU32::new(hz),
            pace_divisor: AtomicU8::new(1),
            config_revision: AtomicU32::new(1),
            hmd_connected: AtomicBool::new(true),
            session_active: AtomicBool::new(false),
            dropped_late_frames: AtomicU64::new(0),
            last_render_work_ns: AtomicU64::new(0),
            last_deadline_missed: AtomicBool::new(false),
            ipd_milli_tenths: AtomicU32::new(env_ipd_tenths(640)),
            visuals: Mutex::new(CompositorVisualSync::default()),
        }
    }
}

impl SharedRuntimeFeedback {
    /// Applies nonblocking server feedback, returning `true` when recommended eye size changed.
    pub fn apply_feedback(&self, fb: ServerFrameFeedbackMsg) -> bool {
        let prev_rev = self
            .config_revision
            .swap(fb.config_revision, Ordering::AcqRel);
        let prev_w = self
            .eye_width
            .swap(fb.recommended_eye_width, Ordering::AcqRel);
        let prev_h = self
            .eye_height
            .swap(fb.recommended_eye_height, Ordering::AcqRel);
        if fb.config_revision != prev_rev {
            self.base_eye_width
                .store(fb.recommended_eye_width, Ordering::Release);
            self.base_eye_height
                .store(fb.recommended_eye_height, Ordering::Release);
        }
        self.sharpness_mille
            .store(u32::from(fb.sharpness_mille), Ordering::Release);
        self.mip_lod_bias_mille
            .store(i32::from(fb.mip_lod_bias_mille), Ordering::Release);
        self.refresh_millihz
            .store(fb.active_refresh_millihz, Ordering::Release);
        let divisor = fb.effective_pace_divisor();
        if self.pace_divisor.swap(divisor, Ordering::AcqRel) != divisor {
            eprintln!(
                "[snail-vrclient] SSW pacing: game at 1/{divisor} of the display rate{}",
                if divisor == 2 { " (locked_half)" } else { "" }
            );
        }
        self.dropped_late_frames
            .store(fb.dropped_late_frames, Ordering::Release);
        prev_w != fb.recommended_eye_width || prev_h != fb.recommended_eye_height
    }

    pub fn record_render_timing(&self, work_ns: u64, deadline_missed: bool) {
        self.last_render_work_ns.store(work_ns, Ordering::Release);
        self.last_deadline_missed
            .store(deadline_missed, Ordering::Release);
    }

    pub fn recommended_eye_size(&self) -> (u32, u32) {
        (
            self.eye_width.load(Ordering::Acquire),
            self.eye_height.load(Ordering::Acquire),
        )
    }

    pub fn refresh_hz(&self) -> f32 {
        self.refresh_millihz.load(Ordering::Acquire) as f32 / 1000.0
    }

    /// Display refreshes per game frame (1, or 2 in `locked_half`).
    pub fn pace_divisor(&self) -> u32 {
        u32::from(self.pace_divisor.load(Ordering::Acquire).max(1))
    }

    pub fn ipd_meters(&self) -> f32 {
        self.ipd_milli_tenths.load(Ordering::Acquire) as f32 * 0.0001
    }
}

/// [`DynamicRenderTargetSink`] adapter backed directly by `snail-vrclient` atomics & events.
pub struct VrClientRenderTargetSink {
    feedback: Arc<SharedRuntimeFeedback>,
    events: Arc<Mutex<VecDeque<VREvent_t>>>,
}

impl VrClientRenderTargetSink {
    pub fn new(
        feedback: Arc<SharedRuntimeFeedback>,
        events: Arc<Mutex<VecDeque<VREvent_t>>>,
    ) -> Self {
        Self { feedback, events }
    }
}

impl DynamicRenderTargetSink for VrClientRenderTargetSink {
    fn base_render_size(&self) -> (u32, u32) {
        (
            self.feedback.base_eye_width.load(Ordering::Acquire),
            self.feedback.base_eye_height.load(Ordering::Acquire),
        )
    }

    fn apply_recommended_render_size(&mut self, geometry: RenderTargetGeometry) {
        self.feedback
            .base_eye_width
            .store(geometry.base_width.max(64), Ordering::Release);
        self.feedback
            .base_eye_height
            .store(geometry.base_height.max(64), Ordering::Release);
        let prev_w = self
            .feedback
            .eye_width
            .swap(geometry.target_width.max(64), Ordering::AcqRel);
        let prev_h = self
            .feedback
            .eye_height
            .swap(geometry.target_height.max(64), Ordering::AcqRel);
        self.feedback
            .sharpness_mille
            .store(u32::from(geometry.sharpness_mille), Ordering::Release);
        self.feedback
            .mip_lod_bias_mille
            .store(i32::from(geometry.mip_lod_bias_mille), Ordering::Release);
        if prev_w != geometry.target_width || prev_h != geometry.target_height {
            push_section_setting_changed(&self.events);
        }
    }

    fn poll_render_timing(&mut self) -> Option<RenderTimingFeedback> {
        let work_ns = self.feedback.last_render_work_ns.load(Ordering::Acquire);
        if work_ns == 0 {
            return None;
        }
        Some(RenderTimingFeedback {
            gpu_render_ns: Some(work_ns),
            cpu_submit_ns: None,
            encode_ns: 0,
            deadline_missed: self.feedback.last_deadline_missed.load(Ordering::Acquire),
        })
    }
}

pub enum FrameWorkItem {
    RegisterImage {
        msg: RegisterImageMsg,
        dmabuf_fd: OwnedFd,
    },
    UnregisterImage(UnregisterImageMsg),
    SubmitEye {
        msg: SubmitEyeMsg,
        acquire_sync_fd: Option<OwnedFd>,
    },
    UploadRawImage {
        msg: UploadRawImageMsg,
        rgba_fd: OwnedFd,
    },
    OverlayLayer(OverlayLayerMsg),
    CompositorVisuals(CompositorVisualsMsg),
}

#[derive(Default)]
struct FrameQueue {
    items: VecDeque<FrameWorkItem>,
    droppable_len: usize,
    closed: bool,
}

fn is_control(item: &FrameWorkItem) -> bool {
    matches!(
        item,
        FrameWorkItem::RegisterImage { .. } | FrameWorkItem::UnregisterImage(_)
    )
}

impl FrameQueue {
    fn enqueue(&mut self, item: FrameWorkItem) -> bool {
        if self.closed {
            return false;
        }
        match item {
            FrameWorkItem::RegisterImage { .. } => {
                self.items.push_back(item);
                true
            }
            FrameWorkItem::UnregisterImage(unreg) => {
                let has_unsent_register = self.items.iter().any(|existing| {
                    matches!(
                        existing,
                        FrameWorkItem::RegisterImage { msg, .. } if msg.image_id == unreg.image_id
                    )
                });
                if has_unsent_register {
                    // Cancel the unsent RegisterImage and any queued SubmitEye referencing it so
                    // the DMA-BUF FD is released immediately without a round-trip.
                    self.items.retain(|existing| match existing {
                        FrameWorkItem::RegisterImage { msg, .. } => msg.image_id != unreg.image_id,
                        FrameWorkItem::SubmitEye { msg, .. } => msg.image_id != unreg.image_id,
                        _ => true,
                    });
                    self.droppable_len = self.items.iter().filter(|i| !is_control(i)).count();
                } else {
                    self.items.push_back(FrameWorkItem::UnregisterImage(unreg));
                }
                true
            }
            other => {
                if self.droppable_len >= MAX_FRAME_QUEUE {
                    return false;
                }
                self.items.push_back(other);
                self.droppable_len += 1;
                true
            }
        }
    }

    fn pop_front(&mut self) -> Option<FrameWorkItem> {
        let item = self.items.pop_front()?;
        if !is_control(&item) {
            self.droppable_len = self.droppable_len.saturating_sub(1);
        }
        Some(item)
    }

    fn drop_droppable(&mut self) {
        self.items.retain(is_control);
        self.droppable_len = 0;
    }

    fn clear(&mut self) {
        self.items.clear();
        self.droppable_len = 0;
    }
}

pub struct IpcWorkers {
    stop: Arc<AtomicBool>,
    latest_pose: Arc<Mutex<Option<PoseV2Reply>>>,
    haptic_tx: mpsc::SyncSender<HapticPulseCmd>,
    /// Single FIFO queue shared with the frame worker so `RegisterImage` / `UnregisterImage`
    /// preserve exact order relative to `SubmitEye` and wake the worker immediately.
    frame_queue: Arc<(Mutex<FrameQueue>, Condvar)>,
    pub feedback: Arc<SharedRuntimeFeedback>,
    pose_thread: Option<JoinHandle<()>>,
    frame_thread: Option<JoinHandle<()>>,
}

impl IpcWorkers {
    pub fn start(
        pose_socket: Option<PathBuf>,
        frame_socket: Option<PathBuf>,
        feedback: Arc<SharedRuntimeFeedback>,
        events: Arc<Mutex<VecDeque<VREvent_t>>>,
    ) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let latest_pose = Arc::new(Mutex::new(None));
        let (haptic_tx, haptic_rx) = mpsc::sync_channel(MAX_HAPTIC_QUEUE);
        let frame_queue = Arc::new((Mutex::new(FrameQueue::default()), Condvar::new()));

        let pose_thread = {
            let stop = stop.clone();
            let latest = latest_pose.clone();
            let fb = feedback.clone();
            let ev = events.clone();
            thread::Builder::new()
                .name("snail-vrclient-pose".into())
                .spawn(move || run_pose_worker(pose_socket, stop, latest, haptic_rx, fb, ev))
                .ok()
        };

        let frame_thread = {
            let stop = stop.clone();
            let queue = frame_queue.clone();
            let fb = feedback.clone();
            let ev = events;
            thread::Builder::new()
                .name("snail-vrclient-frame".into())
                .spawn(move || run_frame_worker(frame_socket, stop, queue, fb, ev))
                .ok()
        };

        Self {
            stop,
            latest_pose,
            haptic_tx,
            frame_queue,
            feedback,
            pose_thread,
            frame_thread,
        }
    }

    pub fn latest_pose_snapshot(&self) -> Option<PoseV2Reply> {
        self.latest_pose.lock().ok().and_then(|g| *g)
    }

    pub fn enqueue_haptic(&self, cmd: HapticPulseCmd) {
        let _ = self.haptic_tx.try_send(cmd);
    }

    /// Frame items (`SubmitEye`, overlays, visuals, raw uploads) are droppable when the queue
    /// is full and return `false`. `RegisterImage` / `UnregisterImage` are never dropped (`true`
    /// unless the worker is shutting down).
    pub fn enqueue_frame(&self, item: FrameWorkItem) -> bool {
        let (lock, cvar) = &*self.frame_queue;
        let Ok(mut q) = lock.lock() else {
            return false;
        };
        let ok = q.enqueue(item);
        if ok {
            cvar.notify_one();
        }
        ok
    }

    pub fn shutdown(&mut self) {
        self.stop.store(true, Ordering::Release);
        {
            let (lock, cvar) = &*self.frame_queue;
            if let Ok(mut q) = lock.lock() {
                q.closed = true;
            }
            cvar.notify_all();
        }
        if let Some(h) = self.pose_thread.take() {
            let _ = h.join();
        }
        if let Some(h) = self.frame_thread.take() {
            let _ = h.join();
        }
    }
}

impl Drop for IpcWorkers {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn run_pose_worker(
    socket: Option<PathBuf>,
    stop: Arc<AtomicBool>,
    latest: Arc<Mutex<Option<PoseV2Reply>>>,
    haptic_rx: mpsc::Receiver<HapticPulseCmd>,
    feedback: Arc<SharedRuntimeFeedback>,
    events: Arc<Mutex<VecDeque<VREvent_t>>>,
) {
    let Some(path) = socket else {
        while !stop.load(Ordering::Acquire) {
            while haptic_rx.try_recv().is_ok() {}
            thread::sleep(Duration::from_millis(10));
        }
        return;
    };

    let mut client: Option<PoseV2Client> = None;
    let mut cursor = PoseCursor::EMPTY;
    let mut next_connect = Instant::now();
    let log_enabled = std::env::var_os("SNAILXR_LOG").is_some_and(|v| v != "0");
    let mut logged_connect_err = false;
    let mut logged_first_updated = false;
    let mut logged_invalidated = false;
    let mut prev_ctrl_connected = [false; 2];

    while !stop.load(Ordering::Acquire) {
        if client.is_none() {
            if Instant::now() >= next_connect {
                match PoseV2Client::connect_timeout(&path, Duration::from_millis(50)) {
                    Ok(c) => {
                        if log_enabled {
                            eprintln!("[snail-vrclient] connected pose IPC: {}", path.display());
                        }
                        client = Some(c);
                        cursor = PoseCursor::EMPTY;
                        logged_connect_err = false;
                        logged_first_updated = false;
                        logged_invalidated = false;
                        feedback.session_active.store(true, Ordering::Release);
                    }
                    Err(err) => {
                        if log_enabled && !logged_connect_err {
                            eprintln!(
                                "[snail-vrclient] pose IPC connect retry ({}): {err}",
                                path.display()
                            );
                            logged_connect_err = true;
                        }
                        next_connect = Instant::now() + Duration::from_millis(50);
                    }
                }
            } else {
                while haptic_rx.try_recv().is_ok() {}
                thread::sleep(Duration::from_millis(5));
                continue;
            }
        }

        let Some(ref mut c) = client else { continue };

        let mut pending_haptics = VecDeque::with_capacity(4);
        while let Ok(cmd) = haptic_rx.try_recv() {
            pending_haptics.push_back(cmd);
        }

        let io_res = if let Some(cmd) = pending_haptics.pop_front() {
            c.send_haptic_timeout(cursor, cmd, Duration::from_millis(20))
        } else {
            c.request_latest_timeout(cursor, Duration::from_millis(20))
        };

        match io_res {
            Ok(reply) => {
                if matches!(reply.head.state, PoseReplyState::Busy) {
                    // Transient server slot contention: retain last valid pose and session state
                    // instead of clobbering `latest` with an invalid identity frame.
                    thread::sleep(Duration::from_millis(1));
                    continue;
                }
                cursor = cursor.after(reply.head);
                if log_enabled {
                    match reply.head.state {
                        PoseReplyState::Updated(u) => {
                            logged_invalidated = false;
                            if !logged_first_updated {
                                eprintln!(
                                    "[snail-vrclient] pose IPC first Updated seq={} pos={:?} ori={:?} left={} right={}",
                                    u.sequence,
                                    u.head.pose.position,
                                    u.head.pose.orientation,
                                    reply.left.connected,
                                    reply.right.connected
                                );
                                logged_first_updated = true;
                            }
                        }
                        PoseReplyState::Unchanged(_) => {
                            logged_invalidated = false;
                        }
                        PoseReplyState::Invalidated(reason) => {
                            logged_first_updated = false;
                            if !logged_invalidated {
                                eprintln!("[snail-vrclient] pose IPC invalidated: {reason:?}");
                                logged_invalidated = true;
                            }
                        }
                        PoseReplyState::NoSample | PoseReplyState::Busy => {
                            logged_first_updated = false;
                        }
                    }
                }
                let live = matches!(
                    reply.head.state,
                    PoseReplyState::Updated(_) | PoseReplyState::Unchanged(_)
                );
                let was_live = feedback.session_active.swap(live, Ordering::AcqRel);
                feedback.hmd_connected.store(true, Ordering::Release);
                if live && !was_live {
                    push_event_bounded(
                        &events,
                        VREvent_t {
                            eventType: VREvent_TrackedDeviceUserInteractionStarted as u32,
                            trackedDeviceIndex: K_TRACKED_DEVICE_INDEX_HMD,
                            eventAgeSeconds: 0.0,
                            data: VREvent_Data_t::default(),
                        },
                    );
                }
                let curr_ctrl_connected = [reply.left.connected, reply.right.connected];
                for (i, (&was, &now)) in prev_ctrl_connected
                    .iter()
                    .zip(curr_ctrl_connected.iter())
                    .enumerate()
                {
                    if was != now {
                        push_event_bounded(
                            &events,
                            VREvent_t {
                                eventType: if now {
                                    VREvent_TrackedDeviceActivated as u32
                                } else {
                                    VREvent_TrackedDeviceDeactivated as u32
                                },
                                trackedDeviceIndex: (i + 1) as u32,
                                eventAgeSeconds: 0.0,
                                data: VREvent_Data_t::default(),
                            },
                        );
                    }
                }
                prev_ctrl_connected = curr_ctrl_connected;
                if let Ok(mut guard) = latest.lock() {
                    *guard = Some(reply);
                }
            }
            Err(err) => {
                if log_enabled {
                    eprintln!("[snail-vrclient] pose IPC disconnected: {err}");
                }
                client = None;
                cursor = PoseCursor::EMPTY;
                feedback.session_active.store(false, Ordering::Release);
                next_connect = Instant::now() + Duration::from_millis(25);
            }
        }

        // Flush remaining burst haptics while socket is healthy.
        while let (Some(ref mut c), Some(cmd)) = (&mut client, pending_haptics.pop_front()) {
            if let Ok(reply) = c.send_haptic_timeout(cursor, cmd, Duration::from_millis(20)) {
                if !matches!(reply.head.state, PoseReplyState::Busy) {
                    cursor = cursor.after(reply.head);
                    if let Ok(mut guard) = latest.lock() {
                        *guard = Some(reply);
                    }
                }
            } else {
                client = None;
                break;
            }
        }

        thread::sleep(Duration::from_millis(1));
    }
}

fn run_frame_worker(
    socket: Option<PathBuf>,
    stop: Arc<AtomicBool>,
    queue: Arc<(Mutex<FrameQueue>, Condvar)>,
    feedback: Arc<SharedRuntimeFeedback>,
    events: Arc<Mutex<VecDeque<VREvent_t>>>,
) {
    let (lock, cvar) = &*queue;
    let Some(path) = socket else {
        while !stop.load(Ordering::Acquire) {
            let mut q = lock.lock().unwrap_or_else(|e| e.into_inner());
            if q.items.is_empty() && !q.closed {
                let (next_q, _) = cvar
                    .wait_timeout(q, Duration::from_millis(10))
                    .unwrap_or_else(|e| e.into_inner());
                q = next_q;
            }
            // No server to send to: release items (and their dma-buf fds) immediately.
            q.clear();
        }
        return;
    };

    let mut client: Option<FrameIpcClient> = None;
    let mut next_connect = Instant::now();
    let log_enabled = std::env::var_os("SNAILXR_LOG").is_some_and(|v| v != "0");

    while !stop.load(Ordering::Acquire) {
        if client.is_none() && Instant::now() >= next_connect {
            match FrameIpcClient::connect_timeout(&path, Duration::from_millis(50)) {
                Ok(c) => {
                    let _ = c.set_nonblocking(true);
                    if log_enabled {
                        eprintln!("[snail-vrclient] connected frame IPC: {}", path.display());
                    }
                    client = Some(c);
                }
                Err(_) => {
                    next_connect = Instant::now() + Duration::from_millis(50);
                }
            }
        }

        // Drain nonblocking server feedback packets even if app isn't currently submitting.
        if let Some(ref c) = client {
            loop {
                match c.try_recv_feedback() {
                    Ok(Some(msg)) => {
                        if feedback.apply_feedback(msg) {
                            push_section_setting_changed(&events);
                            if log_enabled {
                                eprintln!(
                                    "[snail-vrclient] recommended render size -> {}x{} (rev={} sharp={}‰)",
                                    msg.recommended_eye_width,
                                    msg.recommended_eye_height,
                                    msg.config_revision,
                                    msg.sharpness_mille
                                );
                            }
                        }
                    }
                    Ok(None) => break,
                    Err(_) => {
                        client = None;
                        next_connect = Instant::now() + Duration::from_millis(25);
                        break;
                    }
                }
            }
        }

        if client.is_none() {
            lock.lock()
                .unwrap_or_else(|e| e.into_inner())
                .drop_droppable();
            thread::sleep(Duration::from_millis(2));
            continue;
        }

        let first = {
            let mut q = lock.lock().unwrap_or_else(|e| e.into_inner());
            if q.items.is_empty() && !q.closed && !stop.load(Ordering::Acquire) {
                let (next_q, _) = cvar
                    .wait_timeout(q, Duration::from_millis(2))
                    .unwrap_or_else(|e| e.into_inner());
                q = next_q;
            }
            q.pop_front()
        };

        if let (Some(ref c), Some(first)) = (&client, first) {
            let mut item = Some(first);
            while let Some(next_item) = item.take() {
                if send_frame_item(c, next_item).is_err() {
                    client = None;
                    next_connect = Instant::now() + Duration::from_millis(25);
                    break;
                }
                item = lock.lock().unwrap_or_else(|e| e.into_inner()).pop_front();
            }
        }

        if let Some(ref c) = client {
            let pending_vis = feedback
                .visuals
                .try_lock()
                .ok()
                .and_then(|mut v| v.poll_update(false));
            if let Some(msg) = pending_vis {
                if c.update_compositor_visuals(msg, true).is_err() {
                    client = None;
                    next_connect = Instant::now() + Duration::from_millis(25);
                }
            }
        }
    }
}

fn send_frame_item(c: &FrameIpcClient, item: FrameWorkItem) -> std::io::Result<()> {
    match item {
        FrameWorkItem::RegisterImage { msg, dmabuf_fd } => c.register_image(msg, &dmabuf_fd, false),
        FrameWorkItem::UnregisterImage(msg) => c.unregister_image(msg, false),
        FrameWorkItem::SubmitEye {
            msg,
            acquire_sync_fd,
        } => {
            use std::os::fd::AsRawFd;
            c.submit_eye(msg, acquire_sync_fd.as_ref().map(|f| f.as_raw_fd()), false)
        }
        FrameWorkItem::UploadRawImage { msg, rgba_fd } => c.upload_raw_image(msg, &rgba_fd, false),
        FrameWorkItem::OverlayLayer(msg) => c.update_overlay_layer(msg, false),
        FrameWorkItem::CompositorVisuals(msg) => c.update_compositor_visuals(msg, false),
    }
}

fn env_u32(name: &str, default: u32) -> u32 {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse::<u32>().ok())
        .unwrap_or(default)
}

fn env_ipd_tenths(default: u32) -> u32 {
    std::env::var("SNAILXR_IPD_MM")
        .ok()
        .and_then(|v| v.parse::<f32>().ok())
        .filter(|mm| mm.is_finite() && (50.0..=80.0).contains(mm))
        .map_or(default, |mm| (mm * 10.0).round() as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dummy_fd() -> OwnedFd {
        std::fs::File::open("/dev/null").unwrap().into()
    }

    fn reg(image_id: u64) -> FrameWorkItem {
        FrameWorkItem::RegisterImage {
            msg: RegisterImageMsg {
                image_id,
                width: 64,
                height: 64,
                vk_format: 0,
                sample_count: 1,
                drm_modifier: 0,
                plane_count: 1,
                offsets: [0; 4],
                strides: [256, 0, 0, 0],
                mem_size: 16384,
            },
            dmabuf_fd: dummy_fd(),
        }
    }

    fn unreg(image_id: u64) -> FrameWorkItem {
        FrameWorkItem::UnregisterImage(UnregisterImageMsg { image_id })
    }

    fn submit(image_id: u64) -> FrameWorkItem {
        FrameWorkItem::SubmitEye {
            msg: SubmitEyeMsg {
                frame_id: 1,
                eye: 0,
                image_id,
                uv_bounds: [0.0, 0.0, 1.0, 1.0],
                pose_sequence: 1,
                submitted_at_pc_ns: 0,
                has_acquire_sync_fd: false,
                render_work_ns: 0,
                deadline_missed: false,
            },
            acquire_sync_fd: None,
        }
    }

    #[test]
    fn control_items_are_never_dropped_when_frame_queue_is_full() {
        let mut q = FrameQueue::default();
        for i in 0..MAX_FRAME_QUEUE {
            assert!(q.enqueue(submit(i as u64 + 1)));
        }
        assert!(!q.enqueue(submit(999)));
        assert!(q.enqueue(reg(100)));
        assert!(q.enqueue(unreg(50)));
        assert_eq!(q.droppable_len, MAX_FRAME_QUEUE);
        assert_eq!(q.items.len(), MAX_FRAME_QUEUE + 2);
    }

    #[test]
    fn strict_fifo_order_keeps_submit_before_unregister() {
        let mut q = FrameQueue::default();
        assert!(q.enqueue(submit(7)));
        assert!(q.enqueue(unreg(7)));
        assert!(matches!(
            q.pop_front(),
            Some(FrameWorkItem::SubmitEye { msg, .. }) if msg.image_id == 7
        ));
        assert!(matches!(
            q.pop_front(),
            Some(FrameWorkItem::UnregisterImage(msg)) if msg.image_id == 7
        ));
        assert!(q.pop_front().is_none());
    }

    #[test]
    fn unregister_coalesces_unsent_register_and_its_submits() {
        let mut q = FrameQueue::default();
        assert!(q.enqueue(submit(1)));
        assert!(q.enqueue(reg(42)));
        assert!(q.enqueue(submit(42)));
        assert_eq!(q.droppable_len, 2);
        assert!(q.enqueue(unreg(42)));
        assert_eq!(q.droppable_len, 1);
        assert_eq!(q.items.len(), 1);
        assert!(matches!(
            q.pop_front(),
            Some(FrameWorkItem::SubmitEye { msg, .. }) if msg.image_id == 1
        ));
        assert_eq!(q.droppable_len, 0);
    }
}
