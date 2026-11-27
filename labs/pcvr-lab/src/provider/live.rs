//! Controlled own-provider PCVR application. Not a bridge from WiVRn/Monado.
use super::*;
use snail_core::{Pose, TimestampNs};
use snail_gpu::{CalibrationScene, SceneEye, StreamingAvcEncoder, StreamingEncoderReport};
use snail_local_ipc::{
    calibration::{BoundTracking, CalibrationMailbox, CalibrationRequest},
    SystemMonotonicClock,
};
use snail_openxr_provider::RemoteInputClaim;
use snail_protocol::{FrameFlags, FrameMetadata};
use snail_runtime::{
    CalibratedTracking, CalibrationPolicy, CalibrationRecord, RuntimeTracking, SourceSpaceBinding,
};
use snail_server::{
    CalibrationIpcService, CalibrationTrackingSink, LiveEncodedFrame, LiveVideoMailbox,
    M7SyntheticServer, SyntheticServerConfig, SyntheticServerReport, VideoSourceProfile,
};
use std::net::SocketAddr;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc, Arc,
};
use std::thread::{self, JoinHandle};

mod metrics;
use metrics::{pc_delta, AppStages, EncodeStages};

const WIDTH: u32 = 320;
const HEIGHT: u32 = 360;

// Finite CAL-5 experiment: less intentional receive delay, more CPU wakeups.
// The default replay/measurement profile and its clock filter remain unchanged.
const LIVE_RECEIVE_POLL: Duration = Duration::from_micros(250);
const RENDER_INTERVAL: Duration = Duration::from_nanos(33_333_334);
const FRESH_INPUT_WAIT: Duration = Duration::from_millis(12);
// Retained-window p95 was 5.131 ms after single-pass staging. This experimental
// app-side allowance never changes the actual frame's downstream deadline.
const CAPTURE_ENCODE_ALLOWANCE_NS: i64 = 5_200_000;

fn has_render_budget(tracking: RuntimeTracking, now: TimestampNs, reserve_ms: u64) -> bool {
    if CalibrationPolicy::default()
        .check_source_anchor(tracking, now)
        .is_err()
    {
        return false;
    }
    pc_delta(tracking.target_display_time_pc, now).is_ok_and(|lead| {
        i128::from(lead)
            > i128::from(tracking.mapping_uncertainty.as_nanos())
                + i128::from(reserve_ms) * 1_000_000
                + i128::from(CAPTURE_ENCODE_ALLOWANCE_NS)
    })
}

#[derive(Debug, Default)]
struct InputReport {
    installed: u64,
    controls_rejected: u64,
    samples_accepted: u64,
    samples_rejected: u64,
    busy: u64,
    revocations: u64,
}

/// Same-process controlled profile: raw publisher stays on the network worker;
/// native calibration mutation happens on this app owner, outside XR callbacks.
/// The separate-process CAL-4 socket worker remains an independent lab profile.
struct Input {
    claim: RemoteInputClaim,
    consumed: u64,
    invalidation: Option<u64>,
    source: Option<SourceSpaceBinding>,
    last_sample: Option<(SourceSpaceBinding, u32, u64)>,
    latest: Option<BoundTracking>,
    report: InputReport,
}

impl Input {
    fn start(app: &Application) -> Result<Self, String> {
        let claim = RemoteInputClaim::start(app.session, app.space)
            .map_err(|e| format!("select serialized remote input: {e:?}"))?;
        Ok(Self {
            consumed: claim.initial_revision(),
            claim,
            invalidation: None,
            source: None,
            last_sample: None,
            latest: None,
            report: InputReport::default(),
        })
    }
    fn poll(&mut self, app: &Application, mailbox: &CalibrationMailbox) -> Result<(), String> {
        let current = snail_openxr_provider::app_space_binding(app.session, app.space)
            .map_err(|e| format!("input target: {e:?}"))?;
        if current != self.claim.binding() {
            return Err("serialized input target changed".into());
        }
        let reply = mailbox
            .try_reply(CalibrationRequest {
                target: current,
                consumed_spatial_revision: self.consumed,
            })
            .map_err(|e| e.to_string())?;
        if self.invalidation != Some(reply.invalidation_revision)
            || (!reply.busy && self.source != reply.latest.map(|sample| sample.source))
        {
            self.claim
                .revoke()
                .map_err(|e| format!("input revocation: {e:?}"))?;
            self.report.revocations += 1;
            self.last_sample = None;
            self.invalidation = Some(reply.invalidation_revision);
            if !reply.busy {
                self.source = reply.latest.map(|sample| sample.source);
            }
        }
        if reply.busy {
            self.latest = None;
            self.report.busy += 1;
            return Ok(());
        }
        self.latest = reply.latest;
        if let Some(offer) = reply.offer {
            if offer.spatial_revision <= self.consumed {
                return Err("obsolete serialized input control".into());
            }
            let now = SystemMonotonicClock.now().map_err(|e| e.to_string())?;
            let installed = CalibrationRecord::solve(
                offer.source_anchor.source,
                offer.source_anchor.tracking,
                offer.target_anchor,
                offer.spatial_revision,
                now,
                CalibrationPolicy::default(),
            )
            .map_err(|e| e.to_string())
            .and_then(|record| {
                snail_openxr_provider::install_calibration(app.session, app.space, record)
                    .map_err(|e| e.to_string())
            });
            self.consumed = offer.spatial_revision;
            match installed {
                Ok(()) => {
                    self.report.installed += 1;
                    self.last_sample = None;
                }
                Err(error) => {
                    self.report.controls_rejected += 1;
                    println!("REFERENCE_INSTALL_REJECTED {error}");
                }
            }
        }
        if let Some(sample) = reply.latest {
            let identity = (
                sample.source,
                sample.tracking.sequence,
                sample.tracking.mapping_revision,
            );
            if self.last_sample != Some(identity) {
                self.last_sample = Some(identity);
                match snail_openxr_provider::submit_calibrated_tracking(
                    app.session,
                    sample.source,
                    sample.tracking,
                ) {
                    Ok(()) => self.report.samples_accepted += 1,
                    Err(_) => self.report.samples_rejected += 1,
                }
            }
        }
        Ok(())
    }

    /// Application-owned wait, outside XR callbacks and before image acquire.
    /// No sample is reserved/retagged and no source identity is automatically rebound.
    fn wait_for_budget(
        &mut self,
        app: &Application,
        calibration: &CalibrationMailbox,
        video: &LiveVideoMailbox,
        reserve_ms: u64,
    ) -> Result<bool, String> {
        let started = Instant::now();
        loop {
            if video.is_stopped() || !video.is_spatial_revision_active(self.consumed) {
                return Ok(false);
            }
            let now = SystemMonotonicClock.now().map_err(|e| e.to_string())?;
            if self
                .latest
                .is_some_and(|sample| has_render_budget(sample.tracking, now, reserve_ms))
            {
                return Ok(true);
            }
            let elapsed = started.elapsed();
            if elapsed >= FRESH_INPUT_WAIT {
                return Ok(false);
            }
            thread::sleep(LIVE_RECEIVE_POLL.min(FRESH_INPUT_WAIT - elapsed));
            self.poll(app, calibration)?;
        }
    }
}

/// Operator-only hint from the same bounded snapshot used by the app owner.
/// The explicit reference command still re-reads and validates the mailbox;
/// an eligible snapshot neither installs a reference nor reserves this sample.
fn anchor_status(sample: Option<BoundTracking>, now: TimestampNs) -> String {
    let Some(sample) = sample else {
        return "no current sample (absent or mailbox busy)".into();
    };
    let tracking = sample.tracking;
    let policy = CalibrationPolicy::default();
    let admission = policy.check_source_anchor(tracking, now).and_then(|()| {
        snail_runtime::head_reference_pose(tracking.source.head.pose, [0.0; 3]).map(|_| ())
    });
    let delta = |time: TimestampNs| i128::from(time.as_nanos()) - i128::from(now.as_nanos());
    format!(
        "snapshot_admission={admission:?} sequence={} generation={:?} mapping_revision={} uncertainty_ns={} limit_ns={} received_age_ns={} observed_age_ns={} pose_lead_ns={} target_lead_ns={} head={:?}; hint only, c revalidates",
        tracking.sequence,
        sample.source.generation,
        tracking.mapping_revision,
        tracking.mapping_uncertainty.as_nanos(),
        policy.max_mapping_uncertainty.as_nanos(),
        -delta(tracking.received_at_pc),
        -delta(tracking.observed_at_pc),
        delta(tracking.pose_time_pc),
        delta(tracking.target_display_time_pc),
        tracking.source.head.validity,
    )
}

struct Graphics<'a> {
    app: &'a Application,
    swapchain: xr::Swapchain,
    images: [xr::SwapchainImageVulkanKHR; 3],
    scene: CalibrationScene,
}

impl<'a> Graphics<'a> {
    fn new(app: &'a Application, gpu: &GpuDevice) -> Result<Self, String> {
        let scene = CalibrationScene::new(gpu, WIDTH, HEIGHT).map_err(|e| e.to_string())?;
        let create: xr::pfn::CreateSwapchain = app.command(c"xrCreateSwapchain")?;
        let enumerate: xr::pfn::EnumerateSwapchainImages =
            app.command(c"xrEnumerateSwapchainImages")?;
        let mut graphics = Self {
            app,
            swapchain: xr::Swapchain::NULL,
            scene,
            images: [xr::SwapchainImageVulkanKHR {
                ty: xr::SwapchainImageVulkanKHR::TYPE,
                next: ptr::null_mut(),
                image: 0,
            }; 3],
        };
        let info = xr::SwapchainCreateInfo {
            ty: xr::SwapchainCreateInfo::TYPE,
            next: ptr::null(),
            create_flags: xr::SwapchainCreateFlags::EMPTY,
            usage_flags: xr::SwapchainUsageFlags::COLOR_ATTACHMENT
                | xr::SwapchainUsageFlags::TRANSFER_DST,
            format: vk::Format::R8G8B8A8_UNORM.as_raw() as i64,
            sample_count: 1,
            width: WIDTH,
            height: HEIGHT,
            face_count: 1,
            array_size: 2,
            mip_count: 1,
        };
        // SAFETY: initialized supported description; fixed provider-owned swapchain.
        success(unsafe { create(app.session, &info, &mut graphics.swapchain) })?;
        let mut count = 0;
        // SAFETY: fixed typed output matches the advertised capacity and stride.
        success(unsafe {
            enumerate(
                graphics.swapchain,
                3,
                &mut count,
                graphics.images.as_mut_ptr().cast(),
            )
        })?;
        check(count == 3, "live swapchain image capacity changed")?;
        Ok(graphics)
    }

    fn empty(&self, frame: xr::FrameState) -> Result<(), String> {
        let end: xr::pfn::EndFrame = self.app.command(c"xrEndFrame")?;
        let info = xr::FrameEndInfo {
            ty: xr::FrameEndInfo::TYPE,
            next: ptr::null(),
            display_time: frame.predicted_display_time,
            environment_blend_mode: xr::EnvironmentBlendMode::OPAQUE,
            layer_count: 0,
            layers: ptr::null(),
        };
        // SAFETY: frame was begun, empty projection has no resource ownership.
        success(unsafe { end(self.app.session, &info) })
    }

    fn render(&mut self, frame: xr::FrameState, views: [xr::View; 2]) -> Result<(), String> {
        let acquire: xr::pfn::AcquireSwapchainImage =
            self.app.command(c"xrAcquireSwapchainImage")?;
        let wait: xr::pfn::WaitSwapchainImage = self.app.command(c"xrWaitSwapchainImage")?;
        let release: xr::pfn::ReleaseSwapchainImage =
            self.app.command(c"xrReleaseSwapchainImage")?;
        let end: xr::pfn::EndFrame = self.app.command(c"xrEndFrame")?;
        let mut index = 0;
        // SAFETY: live swapchain; zero-time Wait never waits for a producer/encoder.
        success(unsafe { acquire(self.swapchain, ptr::null(), &mut index) })?;
        let wait_info = xr::SwapchainImageWaitInfo {
            ty: xr::SwapchainImageWaitInfo::TYPE,
            next: ptr::null(),
            timeout: xr::Duration::from_nanos(0),
        };
        // SAFETY: ordered acquired lease, initialized Wait input.
        success(unsafe { wait(self.swapchain, &wait_info) })?;
        let image = self
            .images
            .get(index as usize)
            .ok_or("invalid live image index")?;
        let eyes = views.map(|view| SceneEye {
            pose: Pose {
                position: [
                    view.pose.position.x,
                    view.pose.position.y,
                    view.pose.position.z,
                ],
                orientation: [
                    view.pose.orientation.x,
                    view.pose.orientation.y,
                    view.pose.orientation.z,
                    view.pose.orientation.w,
                ],
                ..Pose::IDENTITY
            },
            fov: [
                view.fov.angle_left,
                view.fov.angle_right,
                view.fov.angle_up,
                view.fov.angle_down,
            ],
        });
        // SAFETY: this application owns the waited RGBA8 image, its exact extent,
        // layout and transfer usage. Rendering completes before the lease release.
        unsafe { self.scene.render(vk::Image::from_raw(image.image), eyes) }
            .map_err(|e| e.to_string())?;
        // SAFETY: producer fence completed and layout restored before release.
        success(unsafe { release(self.swapchain, ptr::null()) })?;
        let projection_views =
            std::array::from_fn::<_, 2, _>(|eye| xr::CompositionLayerProjectionView {
                ty: xr::CompositionLayerProjectionView::TYPE,
                next: ptr::null(),
                pose: views[eye].pose,
                fov: views[eye].fov,
                sub_image: xr::SwapchainSubImage {
                    swapchain: self.swapchain,
                    image_rect: xr::Rect2Di {
                        offset: xr::Offset2Di { x: 0, y: 0 },
                        extent: xr::Extent2Di {
                            width: WIDTH as i32,
                            height: HEIGHT as i32,
                        },
                    },
                    image_array_index: eye as u32,
                },
            });
        let projection = xr::CompositionLayerProjection {
            ty: xr::CompositionLayerProjection::TYPE,
            next: ptr::null(),
            layer_flags: xr::CompositionLayerFlags::EMPTY,
            space: self.app.space,
            view_count: 2,
            views: projection_views.as_ptr(),
        };
        let layers = [(&projection as *const xr::CompositionLayerProjection)
            .cast::<xr::CompositionLayerBaseHeader>()];
        let info = xr::FrameEndInfo {
            ty: xr::FrameEndInfo::TYPE,
            next: ptr::null(),
            display_time: frame.predicted_display_time,
            environment_blend_mode: xr::EnvironmentBlendMode::OPAQUE,
            layer_count: 1,
            layers: layers.as_ptr(),
        };
        // SAFETY: released provider-owned images with the exact poses/FOV drawn.
        success(unsafe { end(self.app.session, &info) })
    }
}

impl Drop for Graphics<'_> {
    fn drop(&mut self) {
        if self.swapchain != xr::Swapchain::NULL {
            if let Ok(destroy) = self
                .app
                .command::<xr::pfn::DestroySwapchain>(c"xrDestroySwapchain")
            {
                // SAFETY: app outlives this guard; provider retains in-flight source
                // ownership and serializes its own lifecycle teardown.
                unsafe {
                    destroy(self.swapchain);
                }
            }
        }
    }
}

struct EncodeJob {
    tracking: CalibratedTracking,
    render_started: TimestampNs,
    render_completed: TimestampNs,
}
struct EncodingReport {
    encoder: StreamingEncoderReport,
    stages: EncodeStages,
    shutdown_discards: u64,
}
struct Workers {
    mailbox: LiveVideoMailbox,
    stop: Arc<AtomicBool>,
    busy: Arc<AtomicBool>,
    jobs: mpsc::SyncSender<EncodeJob>,
    encoder: Option<JoinHandle<Result<EncodingReport, String>>>,
    server: Option<JoinHandle<Result<SyntheticServerReport, String>>>,
}

impl Workers {
    fn stop(&mut self) {
        self.mailbox.stop();
        self.stop.store(true, Ordering::Release);
    }
}
impl Drop for Workers {
    fn drop(&mut self) {
        self.stop();
        if let Some(thread) = self.encoder.take() {
            let _ = thread.join();
        }
        if let Some(thread) = self.server.take() {
            let _ = thread.join();
        }
    }
}

fn encoder_loop(
    mut encoder: StreamingAvcEncoder,
    jobs: mpsc::Receiver<EncodeJob>,
    mailbox: LiveVideoMailbox,
    stop: Arc<AtomicBool>,
    busy: Arc<AtomicBool>,
    readback: snail_openxr_provider::CaptureConsumer,
    reserve_ms: u64,
) -> Result<EncodingReport, String> {
    let mut pending = None;
    let mut capture = None;
    let mut stages = EncodeStages::default();
    let mut shutdown_discards = 0;
    loop {
        if pending.is_none() && capture.is_none() {
            match jobs.try_recv() {
                Ok(job) => {
                    let received = SystemMonotonicClock.now().map_err(|e| e.to_string())?;
                    stages
                        .worker_delay
                        .duration(received, job.render_completed)?;
                    capture = Some(PendingCapture {
                        job,
                        eyes: [None, None],
                        started: Instant::now(),
                    });
                }
                Err(mpsc::TryRecvError::Empty) if stop.load(Ordering::Acquire) => break,
                Err(mpsc::TryRecvError::Empty) => {}
                Err(mpsc::TryRecvError::Disconnected) => break,
            }
        }
        if let Some((input, job)) = poll_capture(&mut capture, &readback, &mut stages)? {
            let submitted = SystemMonotonicClock.now().map_err(|e| e.to_string())?;
            stages
                .target_lead_before_encode
                .duration(job.tracking.original.target_display_time_pc, submitted)?;
            if !encoder.try_submit(input)? {
                return Err("single-credit job unexpectedly busy".into());
            }
            pending = Some((job, submitted));
        }
        if let Some(unit) = encoder.poll()? {
            let (job, submitted) = pending
                .take()
                .ok_or("encoder output lost exact render provenance")?;
            let completed = SystemMonotonicClock.now().map_err(|e| e.to_string())?;
            stages.credit.duration(completed, submitted)?;
            stages
                .render_to_encoded
                .duration(completed, job.render_started)?;
            stages
                .capture_to_encoded
                .duration(completed, unit.source_time)?;
            let tracking = job.tracking;
            let lead = pc_delta(tracking.original.target_display_time_pc, completed)?;
            stages.target_lead_after_encode.observe(lead);
            let budget = i128::from(lead)
                - i128::from(tracking.original.mapping_uncertainty.as_nanos())
                - i128::from(reserve_ms) * 1_000_000;
            stages
                .conservative_budget_after_encode
                .observe(i64::try_from(budget).map_err(|_| "pipeline budget overflow")?);
            let spatial_revision = tracking.spatial_revision;
            let tracking = tracking.original;
            let frame = LiveEncodedFrame {
                spatial_revision,
                codec: snail_codec::VideoCodec::Avc,
                metadata: FrameMetadata {
                    frame_id: unit.frame_id,
                    config_revision: 1,
                    source_time: unit.source_time,
                    target_display_time: tracking.source.target_display_time,
                    render_pose_time: tracking.source.pose_time,
                    render_pose: tracking.source.head.pose,
                    reference_space_generation: tracking.reference_space_generation().get(),
                    flags: FrameFlags::KEYFRAME.union(FrameFlags::REFERENCE_FRAME),
                },
                render_tracking: tracking,
                bytes: unit.bytes,
            };
            if stop.load(Ordering::Acquire) || mailbox.is_stopped() {
                shutdown_discards += 1;
            } else {
                mailbox.try_publish(frame);
            }
            busy.store(false, Ordering::Release);
        }
        if pending.is_some() {
            encoder.wait_for_progress()?;
        } else {
            thread::sleep(LIVE_RECEIVE_POLL);
        }
    }
    Ok(EncodingReport {
        encoder: encoder.report(),
        stages,
        shutdown_discards,
    })
}

struct PendingCapture {
    job: EncodeJob,
    eyes: [Option<CapturedEye>; 2],
    started: Instant,
}

fn poll_capture(
    pending: &mut Option<PendingCapture>,
    readback: &snail_openxr_provider::CaptureConsumer,
    stages: &mut EncodeStages,
) -> Result<Option<(EncoderFrame, EncodeJob)>, String> {
    let Some(capture) = pending.as_mut() else {
        return Ok(None);
    };
    if capture.started.elapsed() > Duration::from_millis(200) {
        return Err(
            "owned live capture did not complete within 200 ms; stop instead of queuing".into(),
        );
    }
    for _ in 0..2 {
        let eye = readback.try_take()?;
        let Some(eye) = eye else {
            break;
        };
        let index = eye.eye as usize;
        if index > 1 || eye.width != WIDTH || eye.height != HEIGHT || capture.eyes[index].is_some()
        {
            return Err("stereo capture identity/extent/order mismatch".into());
        }
        capture.eyes[index] = Some(eye);
    }
    if capture.eyes.iter().all(Option::is_some) {
        let capture = pending.take().ok_or("capture disappeared")?;
        let [Some(left), Some(right)] = capture.eyes else {
            return Err("incomplete stereo pair".into());
        };
        if left.frame_id != right.frame_id || left.source_time != right.source_time {
            return Err("stereo capture changed source identity/time".into());
        }
        let ready = SystemMonotonicClock.now().map_err(|e| e.to_string())?;
        stages
            .capture_readback
            .duration(ready, capture.job.render_completed)?;
        let nv12 = rgba_stereo_to_nv12(&left.rgba, &right.rgba, WIDTH, HEIGHT)
            .map_err(|e| e.to_string())?;
        let staged = SystemMonotonicClock.now().map_err(|e| e.to_string())?;
        stages.nv12_staging.duration(staged, ready)?;
        return Ok(Some((
            EncoderFrame {
                frame_id: left.frame_id,
                source_time: left.source_time,
                nv12,
            },
            capture.job,
        )));
    }
    Ok(None)
}

/// Reads at most one operator byte without changing shared stdin descriptor
/// flags or leaving a blocked background stdin thread behind at shutdown.
fn operator() -> Result<Option<u8>, String> {
    let mut descriptor = libc::pollfd {
        fd: libc::STDIN_FILENO,
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: one initialized caller-owned poll descriptor, timeout zero.
    let ready = unsafe { libc::poll(&mut descriptor, 1, 0) };
    if ready < 0 {
        return Err(std::io::Error::last_os_error().to_string());
    }
    if ready == 0 || descriptor.revents & libc::POLLIN == 0 {
        return Ok(None);
    }
    let mut byte = 0u8;
    // SAFETY: poll signalled readability, sole reader, one valid writable byte.
    let count = unsafe { libc::read(libc::STDIN_FILENO, (&mut byte as *mut u8).cast(), 1) };
    if count < 0 {
        return Err(std::io::Error::last_os_error().to_string());
    }
    Ok((count == 1).then_some(byte))
}

pub fn run(
    control: SocketAddr,
    realtime: SocketAddr,
    socket: &str,
    duration: Duration,
    backend: HardwareAvcBackend,
) -> Result<(), String> {
    if duration.is_zero() || duration > Duration::from_secs(600) {
        return Err("live duration must be 1–600 s".into());
    }
    let gpu = GpuDevice::create_lab().map_err(|e| e.to_string())?;
    let app = Application::new(Some(&gpu))?;
    let mut graphics = Graphics::new(&app, &gpu)?;
    let ipc = CalibrationIpcService::bind(socket).map_err(|e| e.to_string())?;
    let calibration = ipc.mailbox();
    let mut sink =
        CalibrationTrackingSink::new(calibration.clone(), 1).map_err(|e| e.to_string())?;
    let mut config = SyntheticServerConfig::m7(control, realtime, duration, 18_000);
    config.source = VideoSourceProfile::PcvrAvcSbs;
    config.poll_interval = LIVE_RECEIVE_POLL;
    let server = M7SyntheticServer::bind(config).map_err(|e| e.to_string())?;
    let endpoints = server.endpoints();
    let encoder = StreamingAvcEncoder::start(backend, WIDTH * 2, HEIGHT, Duration::from_secs(2))?;
    // SAFETY: this controlled app owns the borrowed Vulkan context; Workers
    // joins/drops the sole readback consumer before app/session/GPU teardown.
    let readback = unsafe { snail_openxr_provider::capture_consumer() }?;
    let mailbox = LiveVideoMailbox::default();
    let stop = Arc::new(AtomicBool::new(false));
    let busy = Arc::new(AtomicBool::new(false));
    let (send, receive) = mpsc::sync_channel(1);
    let mut workers = Workers {
        mailbox: mailbox.clone(),
        stop: stop.clone(),
        busy: busy.clone(),
        jobs: send,
        encoder: None,
        server: None,
    };
    let encoding_mailbox = mailbox.clone();
    workers.encoder = Some(
        thread::Builder::new()
            .name("snail-live-codec".into())
            .spawn(move || {
                let result = encoder_loop(
                    encoder,
                    receive,
                    encoding_mailbox.clone(),
                    stop,
                    busy,
                    readback,
                    config.min_avc_send_lead_ms,
                );
                if result.is_err() {
                    encoding_mailbox.stop();
                }
                result
            })
            .map_err(|e| e.to_string())?,
    );
    let serving_mailbox = mailbox.clone();
    workers.server = Some(
        thread::Builder::new()
            .name("snail-live-network".into())
            .spawn(move || {
                let result = server
                    .run_with_live_video(&mut sink, serving_mailbox.clone())
                    .map_err(|e| e.to_string());
                serving_mailbox.stop();
                result
            })
            .map_err(|e| e.to_string())?,
    );
    app.begin(false)?;
    let mut consumer = Input::start(&app)?;
    consumer.poll(&app, &calibration)?;
    println!("LIVE_READY gpu={:?} control={} realtime={} calibration={socket}; own ABI, AVC stereo 640x360/30Hz maximum. receive_poll_ns={} sync_rtt_slack_ns={} sync_minimum_samples={} max_mapping_uncertainty_ns={}. No calibration yet. Commands: c + Enter declares CURRENT head=[0,0,0] / forward=-Z (not floor); r revokes; s status (instantaneous hint, c revalidates); q stops. Requires Quest Build 37+ with explicit video=pcvr-avc-sbs; M8 mono is incompatible. Nominal optics; physical approval pending.", gpu.name(), endpoints.control, endpoints.realtime, config.poll_interval.as_nanos(), config.receiver.clock_sync.max_rtt_above_minimum().as_nanos(), config.receiver.clock_sync.minimum_samples(), CalibrationPolicy::default().max_mapping_uncertainty.as_nanos());
    let started = Instant::now();
    let mut last_render = Instant::now()
        .checked_sub(Duration::from_secs(1))
        .ok_or("render timer")?;
    let mut rendered = 0u64;
    let mut no_pose = 0u64;
    let mut credit_skips = 0u64;
    let mut render_budget_skips = 0u64;
    let mut stages = AppStages::default();
    while started.elapsed() < duration && !mailbox.is_stopped() {
        match operator()? {
            Some(b'q') => break,
            Some(b'r') => {
                mailbox.revoke_spatial_revision();
                calibration.invalidate();
                println!("REFERENCE_REVOKED; explicit c required after new source/generation");
            }
            Some(b'c') => {
                mailbox.revoke_spatial_revision();
                let revision = calibration
                    .last_control_revision()
                    .map_err(|e| e.to_string())?
                    .checked_add(1)
                    .ok_or("spatial revision exhausted")?;
                let now = SystemMonotonicClock.now().map_err(|e| e.to_string())?;
                match calibration.request_head_reference([0.0; 3], revision, now) {
                    Ok(()) => {
                        if !mailbox.activate_spatial_revision(revision) { return Err("video source rejected new spatial revision".into()); }
                        println!("REFERENCE_REQUESTED revision={revision}; waiting for provider install; not a physical approval");
                    },
                    Err(error) => println!("REFERENCE_REJECTED {error}; keep Quest tracked, clock synchronized, then retry explicitly"),
                }
            }
            Some(b's') => {
                let now = SystemMonotonicClock.now().map_err(|e| e.to_string())?;
                println!("LIVE_STATUS rendered={rendered} no_pose={no_pose} credit_skips={credit_skips} render_budget_skips={render_budget_skips} consumer={:?} mailbox={:?} anchor={} app_stages={}", consumer.report, mailbox.report(), anchor_status(consumer.latest, now), stages.report());
            }
            _ => {}
        }
        let before_wait = SystemMonotonicClock.now().map_err(|e| e.to_string())?;
        let frame = app.frame()?;
        let after_wait = SystemMonotonicClock.now().map_err(|e| e.to_string())?;
        stages.pacer.duration(after_wait, before_wait)?;
        // Control-path application of the latest raw sample, after the pacer
        // returned and before querying views. No socket/pipe work in a callback.
        consumer.poll(&app, &calibration)?;
        if frame.should_render == xr::FALSE
            || !mailbox.is_spatial_revision_active(consumer.consumed)
        {
            no_pose += 1;
            graphics.empty(frame)?;
            continue;
        }
        if last_render.elapsed() < RENDER_INTERVAL || workers.busy.load(Ordering::Acquire) {
            credit_skips += 1;
            graphics.empty(frame)?;
            continue;
        }
        let wait_started = SystemMonotonicClock.now().map_err(|e| e.to_string())?;
        let eligible =
            consumer.wait_for_budget(&app, &calibration, &mailbox, config.min_avc_send_lead_ms)?;
        let before_views = SystemMonotonicClock.now().map_err(|e| e.to_string())?;
        stages
            .fresh_input_wait
            .duration(before_views, wait_started)?;
        if !eligible {
            render_budget_skips += 1;
            graphics.empty(frame)?;
            continue;
        }
        let (flags, views) = app.views_in(app.space, frame.predicted_display_time)?;
        let provenance = snail_openxr_provider::last_view_tracking(
            app.session,
            app.space,
            frame.predicted_display_time,
        )
        .map_err(|e| format!("render provenance: {e:?}"))?;
        let located = SystemMonotonicClock.now().map_err(|e| e.to_string())?;
        stages.view_query.duration(located, before_views)?;
        if frame.should_render == xr::FALSE
            || !flags.contains(
                xr::ViewStateFlags::POSITION_VALID | xr::ViewStateFlags::ORIENTATION_VALID,
            )
            || provenance
                .is_none_or(|pose| !mailbox.is_spatial_revision_active(pose.spatial_revision))
        {
            no_pose += 1;
            graphics.empty(frame)?;
        } else {
            let tracking = provenance.ok_or("validated live provenance missing")?;
            let render_started = SystemMonotonicClock.now().map_err(|e| e.to_string())?;
            if !has_render_budget(
                tracking.original,
                render_started,
                config.min_avc_send_lead_ms,
            ) {
                render_budget_skips += 1;
                graphics.empty(frame)?;
                continue;
            }
            if workers
                .busy
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_err()
            {
                credit_skips += 1;
                graphics.empty(frame)?;
                continue;
            }
            // Cap actual render starts, not render completion plus another period.
            last_render = Instant::now();
            stages
                .target_lead_before_render
                .duration(tracking.original.target_display_time_pc, render_started)?;
            stages
                .observation_age_before_render
                .duration(render_started, tracking.original.observed_at_pc)?;
            graphics.render(frame, views)?;
            let render_completed = SystemMonotonicClock.now().map_err(|e| e.to_string())?;
            stages
                .render_submit
                .duration(render_completed, render_started)?;
            workers
                .jobs
                .try_send(EncodeJob {
                    tracking,
                    render_started,
                    render_completed,
                })
                .map_err(|e| format!("bounded capture credit handoff: {e}"))?;
            rendered += 1;
        }
    }
    workers.stop();
    consumer
        .claim
        .revoke()
        .map_err(|e| format!("stop input: {e:?}"))?;
    let encoded = workers
        .encoder
        .take()
        .ok_or("missing codec worker")?
        .join()
        .map_err(|_| "codec worker panicked")??;
    let server_report = workers
        .server
        .take()
        .ok_or("missing network worker")?
        .join()
        .map_err(|_| "network worker panicked")??;
    let capture =
        snail_openxr_provider::capture_report().map_err(|e| format!("capture report: {e:?}"))?;
    app.stop()?;
    let ipc_report = ipc.shutdown().map_err(|e| e.to_string())?;
    println!(
        "LIVE_PIPELINE capture_encode_allowance_ns={CAPTURE_ENCODE_ALLOWANCE_NS} fresh_input_wait_limit_ns={} shutdown_discards={} app_stages={} encode_stages={}",
        FRESH_INPUT_WAIT.as_nanos(),
        encoded.shutdown_discards,
        stages.report(),
        encoded.stages.report()
    );
    println!("LIVE_DONE rendered={rendered} no_pose={no_pose} credit_skips={credit_skips} render_budget_skips={render_budget_skips} encoder={:?} capture={capture:?} serialized_input={:?} ipc={ipc_report:?} mailbox={:?} server={server_report:#?}; visual/physical alignment and end-to-end latency are NOT automatically approved", encoded.encoder, consumer.report, mailbox.report());
    Ok(())
}

/// Real GPU qualification with scripted *synthetic* views, never Quest tracking.
pub fn scene_check() -> Result<(), String> {
    let gpu = GpuDevice::create_lab().map_err(|e| e.to_string())?;
    let app = Application::new(Some(&gpu))?;
    let mut graphics = Graphics::new(&app, &gpu)?;
    app.begin(false)?;
    let mut signatures = [[0u64; 2]; 3];
    let mut pair_difference = 0u64;
    for (pass, signature) in signatures.iter_mut().enumerate() {
        let frame = app.frame()?;
        let mut views = app.views(frame.predicted_display_time)?;
        for view in &mut views {
            view.pose.position = xr::Vector3f {
                x: if pass == 1 { 0.15 } else { 0.0 } + view.pose.position.x,
                y: 0.0,
                z: 0.0,
            };
            if pass == 2 {
                view.pose.orientation = xr::Quaternionf {
                    x: 0.0,
                    y: 0.1f32.sin(),
                    z: 0.0,
                    w: 0.1f32.cos(),
                };
            }
        }
        graphics.render(frame, views)?;
        let mut eyes = [None, None];
        let started = Instant::now();
        while eyes.iter().any(Option::is_none) {
            if let Some(eye) = snail_openxr_provider::take_capture()? {
                let index = eye.eye as usize;
                if index > 1 || eyes[index].is_some() {
                    return Err("scene check eye identity changed".into());
                }
                eyes[index] = Some(eye);
            }
            if started.elapsed() > Duration::from_secs(2) {
                return Err("scene check capture timeout".into());
            }
            thread::sleep(Duration::from_millis(1));
        }
        let [Some(left), Some(right)] = eyes else {
            return Err("scene pair missing".into());
        };
        check(
            left.frame_id == right.frame_id && left.source_time == right.source_time,
            "scene provenance mismatch",
        )?;
        for (index, eye) in [&left, &right].into_iter().enumerate() {
            signature[index] = eye.rgba.iter().enumerate().fold(0u64, |hash, (i, b)| {
                hash.wrapping_add((i as u64 + 1) * u64::from(*b))
            });
        }
        pair_difference += left
            .rgba
            .iter()
            .zip(&right.rgba)
            .filter(|(a, b)| a != b)
            .count() as u64;
        check(
            rgba_stereo_to_nv12(&left.rgba, &right.rgba, WIDTH, HEIGHT)
                .map_err(|e| e.to_string())?
                .len()
                == 640 * 360 * 3 / 2,
            "scene NV12 extent mismatch",
        )?;
    }
    check(
        signatures[0] != signatures[1] && signatures[0] != signatures[2] && pair_difference > 100,
        "GPU scene did not respond to translation/rotation or stereo eye offsets",
    )?;
    app.stop()?;
    println!("SCENE_CHECK passed gpu={:?} signatures={signatures:?} differing_eye_bytes={pair_difference}; real Vulkan compute/projection/capture 2x320x360 + NV12. Scripted views only; NOT physical alignment/Quest/streaming approval.", gpu.name());
    Ok(())
}

#[cfg(test)]
mod status_tests {
    use super::*;
    use snail_core::{
        DurationNs, PoseComponentState, PoseSample, PoseValidity, ReferenceSpaceGeneration,
        SessionId, TrackingSnapshot,
    };
    use snail_runtime::RuntimeTracking;

    fn pc(nanos: u64) -> TimestampNs {
        TimestampNs::new(ClockDomain::Pc, nanos)
    }

    fn sample() -> BoundTracking {
        let headset = |nanos| TimestampNs::new(ClockDomain::Headset, nanos);
        BoundTracking {
            source: SourceSpaceBinding {
                publisher_epoch: 1,
                session_id: SessionId::new(7),
                space_id: 1,
                generation: ReferenceSpaceGeneration::INITIAL,
            },
            tracking: RuntimeTracking {
                session_id: SessionId::new(7),
                sequence: 3,
                source: TrackingSnapshot {
                    observed_time: headset(100_000_000),
                    pose_time: headset(110_000_000),
                    target_display_time: headset(110_000_000),
                    reference_space_generation: ReferenceSpaceGeneration::INITIAL,
                    head: PoseSample {
                        pose: Pose::IDENTITY,
                        validity: PoseValidity {
                            position: PoseComponentState::Tracked,
                            orientation: PoseComponentState::Tracked,
                            linear_velocity_valid: false,
                            angular_velocity_valid: false,
                        },
                        predicted: true,
                    },
                    controllers: [None, None],
                },
                received_at_pc: pc(1_001_000_000),
                observed_at_pc: pc(1_000_000_000),
                pose_time_pc: pc(1_010_000_000),
                target_display_time_pc: pc(1_010_000_000),
                mapping_revision: 1,
                mapping_uncertainty: DurationNs::new(500_000),
            },
        }
    }

    #[test]
    fn status_has_signed_original_times_and_does_not_modify_sample() {
        let sample = sample();
        let saved = sample;
        let status = anchor_status(Some(sample), pc(1_002_000_000));
        assert!(status.contains("snapshot_admission=Ok(())"));
        assert!(status.contains("received_age_ns=1000000"));
        assert!(status.contains("observed_age_ns=2000000"));
        assert!(status.contains("pose_lead_ns=8000000"));
        assert!(status.contains("hint only, c revalidates"));
        assert_eq!(sample, saved);
    }

    #[test]
    fn status_preserves_uncertainty_and_staleness_guards() {
        let mut sample = sample();
        sample.tracking.mapping_uncertainty = DurationNs::new(2_000_001);
        assert!(anchor_status(Some(sample), pc(1_002_000_000)).contains("Err(UncertainClock)"));
        sample.tracking.mapping_uncertainty = DurationNs::new(500_000);
        assert!(anchor_status(Some(sample), pc(1_100_000_000)).contains("Err(StaleSample)"));
        assert!(anchor_status(None, pc(1_002_000_000)).contains("no current sample"));
    }

    #[test]
    fn fresh_capture_budget_requires_strict_original_slack_without_retagging() {
        let mut sample = sample();
        let now = pc(1_002_000_000);
        assert!(!has_render_budget(sample.tracking, now, 8));
        sample.tracking.target_display_time_pc = pc(1_015_700_000);
        sample.tracking.pose_time_pc = sample.tracking.target_display_time_pc;
        sample.tracking.source.target_display_time =
            TimestampNs::new(ClockDomain::Headset, 115_700_000);
        sample.tracking.source.pose_time = sample.tracking.source.target_display_time;
        // 13.7 ms == 8 ms + 0.5 ms + 5.2 ms: no positive residual slack.
        assert!(!has_render_budget(sample.tracking, now, 8));
        sample.tracking.target_display_time_pc = pc(1_015_700_001);
        sample.tracking.pose_time_pc = sample.tracking.target_display_time_pc;
        sample.tracking.source.target_display_time =
            TimestampNs::new(ClockDomain::Headset, 115_700_001);
        sample.tracking.source.pose_time = sample.tracking.source.target_display_time;
        let saved = sample;
        assert!(has_render_budget(sample.tracking, now, 8));
        assert!(!has_render_budget(sample.tracking, now, 9));
        assert_eq!(sample, saved);
    }

    #[test]
    fn render_budget_does_not_bypass_tracking_clock_or_head_policy() {
        let mut sample = sample();
        sample.tracking.target_display_time_pc = pc(1_020_000_000);
        sample.tracking.pose_time_pc = sample.tracking.target_display_time_pc;
        sample.tracking.source.target_display_time =
            TimestampNs::new(ClockDomain::Headset, 120_000_000);
        sample.tracking.source.pose_time = sample.tracking.source.target_display_time;
        let now = pc(1_002_000_000);
        assert!(has_render_budget(sample.tracking, now, 8));
        let valid = sample;
        sample.tracking.mapping_uncertainty = DurationNs::new(2_000_001);
        assert!(!has_render_budget(sample.tracking, now, 8));
        sample = valid;
        sample.tracking.source.head.validity.position = PoseComponentState::Invalid;
        assert!(!has_render_budget(sample.tracking, now, 8));
        sample = valid;
        assert!(!has_render_budget(sample.tracking, pc(1_100_000_000), 8));
        assert!(!has_render_budget(
            sample.tracking,
            TimestampNs::new(ClockDomain::Headset, now.as_nanos()),
            8
        ));
        sample.tracking.target_display_time_pc =
            TimestampNs::new(ClockDomain::Headset, 1_020_000_000);
        assert!(!has_render_budget(sample.tracking, now, 8));
    }
}
