//! Canal B (`FrameIpc`) host service, `ZeroCopyVideoSession` bridge, and live resolution controller.

use std::io::{self, Read, Seek, SeekFrom};
use std::os::fd::OwnedFd;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use snail_codec::{AccessUnitDependency, VideoCodec};
use snail_core::{
    ControllerPoseSample, FrameId, Pose, SessionId, StreamConfiguration, TimestampNs,
    TrackingSnapshot,
};
use snail_gpu::{
    CompositorRenderParams, EncodedAccessUnit, GpuDevice, GpuMotionEstimator, ImportedDmaBufImage,
    OverlayRenderQuad, ResampleQuality, SamplingStats, VaapiCodec, ZeroCopyVideoSession,
};
use snail_local_ipc::{
    CompositorVisualsMsg, FrameClientMessage, FrameIpcListener, FrameIpcServerConn,
    LatestPoseInputSlot, OverlayLayerMsg, PoseUpdate, ServerFrameFeedbackMsg, SlotSnapshot,
    SubmitEyeMsg, SystemMonotonicClock, TouchPlusControllerState, MAX_COMPOSITOR_OVERLAY_SLOTS,
    MAX_RAW_UPLOAD_BYTES, OVERLAY_TRANSFORM_ABSOLUTE_SEATED, OVERLAY_TRANSFORM_HEAD_RELATIVE,
    OVERLAY_TRANSFORM_LEFT_CONTROLLER, OVERLAY_TRANSFORM_RIGHT_CONTROLLER,
};
use snail_protocol::{
    CodecId, CodecSet, FrameFlags, FrameMetadata, Sequence, StreamContent, StreamId,
    StreamProtocolConfiguration, StreamReady, StreamStart, VideoFeedback, ViewLayout,
};
use snail_runtime::{
    DynamicRenderTargetSink, NoopRenderTargetSink, RenderTargetGeometry, RenderTimingFeedback,
    RuntimeTracking,
};
use snail_ssw::{EstimatorConfig, EyeIntrinsics, Quat, Scan};
use snail_telemetry::{DrsTelemetry, DrsTelemetrySnapshot, E2eLatencyHooks, E2eLatencySnapshot};
use snail_timing::{
    AutoDrsConfig, AutoDrsController, DrsAction, DrsBudgetSample, RenderScaleMille, SamplingFilter,
    SamplingRecommendation, WindowClassification,
};

use crate::desktop::{
    CaptureTargets, DesktopCapture, DesktopFrame, DesktopLink, DesktopOverlayState,
};
use crate::desktop_layer::{layer_stream_size, LayerEncoder};
use crate::live_video::{
    admit_with_expected_codec, live_pcvr_policy, pre_encode_admit, AdmissionError,
};
use crate::socket_guard::validate_private_socket_parent;
use crate::ssw_record::{SswRecordFrame, SswRecordRequest, SswRecorder};
use crate::ssw_send::{LiveMotionField, SswChain, SswFrame, SswSendStats};
use crate::{LiveEncodedFrame, LiveVideoMailbox};

const FEEDBACK_FLUSH_TIMEOUT: Duration = Duration::from_millis(50);
const MAX_DRAIN_MESSAGES_PER_TICK: usize = 64;

type PendingEye = (SubmitEyeMsg, Option<OwnedFd>);
type ReadyEyePair = (PendingEye, PendingEye);

#[derive(Default)]
struct DrainedIpcBatch {
    progressed: bool,
    disconnected: bool,
    submitted_eyes: u64,
    stale_pairs_dropped: u64,
    released_stale_image_ids: Vec<u64>,
    latest_pair: Option<ReadyEyePair>,
}

/// Drains queued Canal B messages in nonblocking order (`FX-3`), applying every
/// non-eye control/registration/overlay message immediately while keeping only
/// the newest complete `(L, R)` eye pair for composition and encoding.
fn drain_frame_ipc_messages<F>(
    conn: &FrameIpcServerConn,
    pending_left: &mut Option<PendingEye>,
    pending_right: &mut Option<PendingEye>,
    mut on_control: F,
) -> DrainedIpcBatch
where
    F: FnMut(FrameClientMessage),
{
    let mut batch = DrainedIpcBatch::default();
    for _ in 0..MAX_DRAIN_MESSAGES_PER_TICK {
        match conn.recv_message(true) {
            Ok(Some(FrameClientMessage::SubmitEye {
                msg,
                acquire_sync_fd,
            })) => {
                batch.progressed = true;
                batch.submitted_eyes = batch.submitted_eyes.saturating_add(1);
                if msg.eye == 0 {
                    *pending_left = Some((msg, acquire_sync_fd));
                } else {
                    *pending_right = Some((msg, acquire_sync_fd));
                }
                if pending_left.is_some() && pending_right.is_some() {
                    let pair = (pending_left.take().unwrap(), pending_right.take().unwrap());
                    if let Some((_, (old_r, _))) = batch.latest_pair.replace(pair) {
                        batch.stale_pairs_dropped = batch.stale_pairs_dropped.saturating_add(1);
                        batch.released_stale_image_ids.push(old_r.image_id);
                    }
                }
            }
            Ok(Some(FrameClientMessage::UnregisterImage(msg))) => {
                batch.progressed = true;
                if pending_left
                    .as_ref()
                    .is_some_and(|(eye, _)| eye.image_id == msg.image_id)
                {
                    *pending_left = None;
                }
                if pending_right
                    .as_ref()
                    .is_some_and(|(eye, _)| eye.image_id == msg.image_id)
                {
                    *pending_right = None;
                }
                if batch.latest_pair.as_ref().is_some_and(|((l, _), (r, _))| {
                    l.image_id == msg.image_id || r.image_id == msg.image_id
                }) {
                    if let Some((_, (old_r, _))) = batch.latest_pair.take() {
                        batch.stale_pairs_dropped = batch.stale_pairs_dropped.saturating_add(1);
                        batch.released_stale_image_ids.push(old_r.image_id);
                    }
                }
                on_control(FrameClientMessage::UnregisterImage(msg));
            }
            Ok(Some(other)) => {
                batch.progressed = true;
                on_control(other);
            }
            Ok(None) => {
                batch.disconnected = true;
                *pending_left = None;
                *pending_right = None;
                batch.latest_pair = None;
                break;
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => {
                batch.disconnected = true;
                *pending_left = None;
                *pending_right = None;
                batch.latest_pair = None;
                break;
            }
        }
    }
    batch
}

fn video_codec_for(codec: CodecId) -> Result<VideoCodec, String> {
    if codec == CodecId::HEVC {
        Ok(VideoCodec::Hevc)
    } else if codec == CodecId::AVC {
        Ok(VideoCodec::Avc)
    } else {
        Err(format!("unsupported video codec {codec:?}"))
    }
}

fn vaapi_codec_for(codec: CodecId) -> Result<VaapiCodec, String> {
    if codec == CodecId::HEVC {
        Ok(VaapiCodec::Hevc)
    } else if codec == CodecId::AVC {
        Ok(VaapiCodec::H264)
    } else {
        Err(format!("unsupported VA-API codec {codec:?}"))
    }
}

fn session_video_codec(session: &ZeroCopyVideoSession) -> VideoCodec {
    match session.codec() {
        VaapiCodec::Hevc => VideoCodec::Hevc,
        // The headset stream never opens AV1 (only the clip encoder does).
        VaapiCodec::H264 | VaapiCodec::Av1 => VideoCodec::Avc,
    }
}

/// Immutable stream geometry & codec parameters for one revision within an active `SessionId`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DynamicStreamConfig {
    pub stream_id: StreamId,
    pub config_revision: u32,
    pub eye_width: u32,
    pub eye_height: u32,
    pub refresh_millihz: u32,
    pub bitrate_bps: u32,
    pub codec: CodecId,
    /// Immersive (stereo) or desktop (mono) frames. A desktop stream keeps
    /// the frame `2 * eye_width` wide: the encoder pipeline sees the desktop
    /// as two halves.
    pub content: StreamContent,
}

impl DynamicStreamConfig {
    /// Converts eye dimensions to SBS (immersive) or mono (desktop) wire
    /// [`StreamProtocolConfiguration`].
    pub fn protocol_configuration(&self) -> Result<StreamProtocolConfiguration, String> {
        let _ = video_codec_for(self.codec)?;
        let sbs_width = self
            .eye_width
            .checked_mul(2)
            .ok_or_else(|| "SBS stream width overflow".to_string())?;
        let stream = StreamConfiguration::new(
            sbs_width,
            self.eye_height,
            self.refresh_millihz,
            u64::from(self.bitrate_bps),
        )
        .map_err(|e| format!("invalid stream configuration: {e:?}"))?;
        Ok(StreamProtocolConfiguration {
            stream,
            codec: self.codec,
            view_layout: match self.content {
                StreamContent::Immersive => ViewLayout::StereoSideBySide,
                StreamContent::Desktop { .. } => ViewLayout::Mono,
            },
        })
    }

    pub fn fps_num(&self) -> u32 {
        (self.refresh_millihz / 1_000).max(30)
    }

    /// Builds Canal B feedback targeting `snail-vrclient`.
    pub fn to_feedback(
        &self,
        released_image_id: u64,
        dropped_late_frames: u64,
    ) -> ServerFrameFeedbackMsg {
        ServerFrameFeedbackMsg {
            config_revision: self.config_revision,
            recommended_eye_width: self.eye_width,
            recommended_eye_height: self.eye_height,
            active_refresh_millihz: self.refresh_millihz,
            released_image_id,
            dropped_late_frames,
            sharpness_mille: 0,
            mip_lod_bias_mille: 0,
            pace_divisor: 1,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct RenderTargetOverride {
    recommended_eye_width: u32,
    recommended_eye_height: u32,
    sharpness_mille: u16,
    mip_lod_bias_mille: i16,
}

#[derive(Debug)]
struct ControllerState {
    session_id: SessionId,
    active: DynamicStreamConfig,
    /// Server-configured refresh ceiling before per-headset clamping (`FX-4`).
    configured_refresh_millihz: u32,
    /// Negotiated ceiling advertised by the connected headset (`FX-4`).
    headset_refresh_ceiling_millihz: Option<u32>,
    supported_codecs: CodecSet,
    render_override: RenderTargetOverride,
    confirmed: Option<(StreamId, u32)>,
    pending_start: Option<DynamicStreamConfig>,
    unsent_start: Option<(DynamicStreamConfig, FrameId)>,
    next_stream_id_raw: u32,
}

/// Coordinates Level 1 (Quest `StreamStart`/`StreamReady`) & Level 2 (`ServerFrameFeedbackMsg`)
/// resolution transitions inside a single live `SessionId` without tearing down tracking.
pub struct DynamicStreamController {
    inner: Mutex<ControllerState>,
    /// SSW game pacing sent with every feedback (`1` full rate, `2`
    /// `locked_half`; plan PR-9).
    pace_divisor: AtomicU8,
}

impl DynamicStreamController {
    /// Creates a controller starting at `(StreamId(1), config_revision = 1)` waiting for Quest `StreamReady`.
    pub fn new(
        session_id: SessionId,
        eye_width: u32,
        eye_height: u32,
        refresh_millihz: u32,
        bitrate_bps: u32,
    ) -> Result<Arc<Self>, String> {
        Self::create(
            session_id,
            eye_width,
            eye_height,
            refresh_millihz,
            bitrate_bps,
            CodecId::AVC,
            CodecSet::EMPTY.with(CodecId::AVC),
            false,
        )
    }

    /// Creates a controller with an explicit initial codec preference and supported codec set.
    pub fn new_with_codec(
        session_id: SessionId,
        eye_width: u32,
        eye_height: u32,
        refresh_millihz: u32,
        bitrate_bps: u32,
        codec: CodecId,
        supported_codecs: CodecSet,
    ) -> Result<Arc<Self>, String> {
        Self::create(
            session_id,
            eye_width,
            eye_height,
            refresh_millihz,
            bitrate_bps,
            codec,
            supported_codecs,
            false,
        )
    }

    /// Creates a pre-confirmed controller for local/standalone loops without Quest TCP control.
    pub fn new_preconfirmed(
        session_id: SessionId,
        eye_width: u32,
        eye_height: u32,
        refresh_millihz: u32,
        bitrate_bps: u32,
    ) -> Result<Arc<Self>, String> {
        Self::create(
            session_id,
            eye_width,
            eye_height,
            refresh_millihz,
            bitrate_bps,
            CodecId::AVC,
            CodecSet::EMPTY.with(CodecId::AVC),
            true,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn create(
        session_id: SessionId,
        eye_width: u32,
        eye_height: u32,
        refresh_millihz: u32,
        bitrate_bps: u32,
        codec: CodecId,
        supported_codecs: CodecSet,
        preconfirmed: bool,
    ) -> Result<Arc<Self>, String> {
        if !supported_codecs.contains(codec) {
            return Err(format!(
                "initial codec {codec:?} missing from supported_codecs"
            ));
        }
        let stream_id = StreamId::new(1).ok_or_else(|| "invalid initial StreamId".to_string())?;
        let active = DynamicStreamConfig {
            stream_id,
            config_revision: 1,
            eye_width,
            eye_height,
            refresh_millihz,
            bitrate_bps,
            codec,
            content: StreamContent::Immersive,
        };
        let _ = active.protocol_configuration()?;
        Ok(Arc::new(Self {
            inner: Mutex::new(ControllerState {
                session_id,
                active,
                configured_refresh_millihz: refresh_millihz,
                headset_refresh_ceiling_millihz: None,
                supported_codecs,
                render_override: RenderTargetOverride {
                    recommended_eye_width: eye_width,
                    recommended_eye_height: eye_height,
                    sharpness_mille: 0,
                    mip_lod_bias_mille: 0,
                },
                confirmed: preconfirmed.then_some((stream_id, 1)),
                pending_start: (!preconfirmed).then_some(active),
                unsent_start: (!preconfirmed).then_some((active, FrameId::new(1))),
                next_stream_id_raw: 2,
            }),
            pace_divisor: AtomicU8::new(1),
        }))
    }

    /// SSW pacing for `snail-vrclient` (1 or 2), sent with the next feedback.
    pub fn set_pace_divisor(&self, divisor: u8) {
        self.pace_divisor
            .store(divisor.clamp(1, 2), Ordering::Release);
    }

    /// The SSW pacing divisor currently sent.
    pub fn pace_divisor(&self) -> u8 {
        self.pace_divisor.load(Ordering::Acquire)
    }

    pub fn supported_codecs(&self) -> CodecSet {
        self.inner.lock().expect("controller lock").supported_codecs
    }

    pub fn set_active_codec(&self, codec: CodecId) -> Result<(), String> {
        let _ = video_codec_for(codec)?;
        let mut guard = self.inner.lock().expect("controller lock");
        if !guard.supported_codecs.contains(codec) {
            return Err(format!("codec {codec:?} not in supported_codecs"));
        }
        guard.active.codec = codec;
        if let Some(pending) = guard.pending_start.as_mut() {
            pending.codec = codec;
        }
        if let Some((unsent, _)) = guard.unsent_start.as_mut() {
            unsent.codec = codec;
        }
        Ok(())
    }

    /// Negotiates the active stream refresh rate against the headset's
    /// advertised ceiling (`FX-4`), restoring up to `configured_refresh_millihz`
    /// if a subsequent headset connects at a higher rate.
    pub fn negotiate_refresh_millihz(
        &self,
        headset_max_millihz: u32,
    ) -> Result<Option<u32>, String> {
        if headset_max_millihz == 0 {
            return Ok(None);
        }
        let ceiling = headset_max_millihz.clamp(30_000, 144_000);
        let mut guard = self.inner.lock().expect("controller lock");
        guard.headset_refresh_ceiling_millihz = Some(ceiling);
        let target = guard.configured_refresh_millihz.min(ceiling);
        if guard.active.refresh_millihz == target {
            return Ok(None);
        }
        let mut candidate = guard.active;
        candidate.refresh_millihz = target;
        let _ = candidate.protocol_configuration()?;
        guard.active.refresh_millihz = target;
        if let Some(pending) = guard.pending_start.as_mut() {
            pending.refresh_millihz = target;
        }
        if let Some((unsent, _)) = guard.unsent_start.as_mut() {
            unsent.refresh_millihz = target;
        }
        Ok(Some(target))
    }

    /// Clamps a requested stream refresh rate against the connected headset's
    /// negotiated refresh ceiling (`FX-4`).
    pub fn effective_refresh_millihz(&self, requested_millihz: u32) -> u32 {
        let guard = self.inner.lock().expect("controller lock");
        guard
            .headset_refresh_ceiling_millihz
            .map_or(requested_millihz, |cap| requested_millihz.min(cap))
    }

    pub fn set_bitrate_bps(&self, bitrate_bps: u32) -> Result<(), String> {
        if bitrate_bps == 0 {
            return Err("bitrate_bps must be nonzero".to_string());
        }
        let mut guard = self.inner.lock().expect("controller lock");
        guard.active.bitrate_bps = bitrate_bps;
        Ok(())
    }

    pub fn session_id(&self) -> SessionId {
        self.inner.lock().expect("controller lock").session_id
    }

    pub fn set_session_id(&self, session_id: SessionId) {
        self.inner.lock().expect("controller lock").session_id = session_id;
    }

    pub fn active_config(&self) -> DynamicStreamConfig {
        self.inner.lock().expect("controller lock").active
    }

    /// Builds Canal B feedback including any Level 2 Auto-DRS render target scale + CAS sharpness.
    pub fn current_feedback(
        &self,
        released_image_id: u64,
        dropped_late_frames: u64,
    ) -> ServerFrameFeedbackMsg {
        let guard = self.inner.lock().expect("controller lock");
        ServerFrameFeedbackMsg {
            config_revision: guard.active.config_revision,
            recommended_eye_width: guard.render_override.recommended_eye_width,
            recommended_eye_height: guard.render_override.recommended_eye_height,
            active_refresh_millihz: guard.active.refresh_millihz,
            released_image_id,
            dropped_late_frames,
            sharpness_mille: guard.render_override.sharpness_mille,
            mip_lod_bias_mille: guard.render_override.mip_lod_bias_mille,
            pace_divisor: self.pace_divisor(),
        }
    }

    /// Updates Level 2 Auto-DRS render target size & sampling hint WITHOUT altering `StreamId` or encoder canvas.
    pub fn set_recommended_render_target(
        &self,
        recommended_eye_width: u32,
        recommended_eye_height: u32,
        sharpness_mille: u16,
        mip_lod_bias_mille: i16,
        released_image_id: u64,
        dropped_late_frames: u64,
    ) -> ServerFrameFeedbackMsg {
        let mut guard = self.inner.lock().expect("controller lock");
        guard.render_override = RenderTargetOverride {
            recommended_eye_width: recommended_eye_width.max(64),
            recommended_eye_height: recommended_eye_height.max(64),
            sharpness_mille: sharpness_mille.min(1_000),
            mip_lod_bias_mille,
        };
        ServerFrameFeedbackMsg {
            config_revision: guard.active.config_revision,
            recommended_eye_width: guard.render_override.recommended_eye_width,
            recommended_eye_height: guard.render_override.recommended_eye_height,
            active_refresh_millihz: guard.active.refresh_millihz,
            released_image_id,
            dropped_late_frames,
            sharpness_mille: guard.render_override.sharpness_mille,
            mip_lod_bias_mille: guard.render_override.mip_lod_bias_mille,
            pace_divisor: self.pace_divisor(),
        }
    }

    /// Returns `(stream_id, config_revision)` confirmed by Quest `StreamReady`, or `None` while pending.
    pub fn confirmed_stream(&self) -> Option<(StreamId, u32)> {
        self.inner.lock().expect("controller lock").confirmed
    }

    /// Allocates a new `StreamId` + `config_revision` inside the same `SessionId` and queues
    /// an immersive [`StreamStart`] for the TCP control loop.
    pub fn request_reconfigure(
        &self,
        eye_width: u32,
        eye_height: u32,
        refresh_millihz: u32,
        bitrate_bps: u32,
        initial_frame_id: FrameId,
        confirm_immediately: bool,
    ) -> Result<(DynamicStreamConfig, StreamStart, ServerFrameFeedbackMsg), String> {
        self.request_reconfigure_with_content(
            eye_width,
            eye_height,
            refresh_millihz,
            bitrate_bps,
            initial_frame_id,
            confirm_immediately,
            StreamContent::Immersive,
        )
    }

    /// [`Self::request_reconfigure`] for a stream showing `content`.
    #[allow(clippy::too_many_arguments)]
    pub fn request_reconfigure_with_content(
        &self,
        eye_width: u32,
        eye_height: u32,
        refresh_millihz: u32,
        bitrate_bps: u32,
        initial_frame_id: FrameId,
        confirm_immediately: bool,
        content: StreamContent,
    ) -> Result<(DynamicStreamConfig, StreamStart, ServerFrameFeedbackMsg), String> {
        let mut guard = self.inner.lock().expect("controller lock");
        let stream_id = StreamId::new(guard.next_stream_id_raw)
            .ok_or_else(|| "exhausted dynamic StreamId range".to_string())?;
        let next_rev = guard
            .active
            .config_revision
            .checked_add(1)
            .ok_or_else(|| "exhausted config_revision range".to_string())?;
        let effective_refresh = guard
            .headset_refresh_ceiling_millihz
            .map_or(refresh_millihz, |cap| refresh_millihz.min(cap));
        let cfg = DynamicStreamConfig {
            stream_id,
            config_revision: next_rev,
            eye_width,
            eye_height,
            refresh_millihz: effective_refresh,
            bitrate_bps,
            codec: guard.active.codec,
            content,
        };
        let proto = cfg.protocol_configuration()?;
        guard.next_stream_id_raw = guard.next_stream_id_raw.saturating_add(1);
        guard.active = cfg;
        if matches!(content, StreamContent::Immersive) {
            guard.configured_refresh_millihz = refresh_millihz;
        }
        guard.render_override = RenderTargetOverride {
            recommended_eye_width: eye_width,
            recommended_eye_height: eye_height,
            sharpness_mille: 0,
            mip_lod_bias_mille: 0,
        };
        if confirm_immediately {
            guard.confirmed = Some((cfg.stream_id, cfg.config_revision));
            guard.pending_start = None;
            guard.unsent_start = None;
        } else {
            guard.pending_start = Some(cfg);
            guard.unsent_start = Some((cfg, initial_frame_id));
        }
        let start = StreamStart {
            sequence: Sequence::new(cfg.config_revision),
            stream_id: cfg.stream_id,
            config_revision: cfg.config_revision,
            initial_frame_id,
            configuration: proto,
            content,
        };
        let mut feedback = cfg.to_feedback(0, 0);
        feedback.pace_divisor = self.pace_divisor();
        Ok((cfg, start, feedback))
    }

    /// Allocates a `StreamId` no main stream of this controller uses (for the
    /// native desktop layer stream).
    pub fn allocate_stream_id(&self) -> Result<StreamId, String> {
        let mut guard = self.inner.lock().expect("controller lock");
        let stream_id = StreamId::new(guard.next_stream_id_raw)
            .ok_or_else(|| "exhausted dynamic StreamId range".to_string())?;
        guard.next_stream_id_raw = guard.next_stream_id_raw.saturating_add(1);
        Ok(stream_id)
    }

    /// Takes any un-transmitted `StreamStart` configuration so the server control loop can send it.
    pub fn take_pending_stream_start(&self) -> Option<(DynamicStreamConfig, FrameId)> {
        self.inner
            .lock()
            .expect("controller lock")
            .unsent_start
            .take()
    }

    /// Confirms a `StreamReady` reply from Quest and promotes the matching `(stream_id, config_revision)`.
    pub fn confirm_stream_ready(&self, ready: StreamReady) -> bool {
        let mut guard = self.inner.lock().expect("controller lock");
        let Some(pending) = guard.pending_start else {
            return false;
        };
        if ready.stream_id == pending.stream_id && ready.config_revision == pending.config_revision
        {
            guard.pending_start = None;
            guard.confirmed = Some((ready.stream_id, ready.config_revision));
            true
        } else {
            false
        }
    }
}

/// Configuration for [`FrameIpcHostService`].
#[derive(Clone, Debug)]
pub struct FrameHostConfig {
    pub frame_socket: PathBuf,
    pub render_node: PathBuf,
    pub initial_eye_width: u32,
    pub initial_eye_height: u32,
    pub refresh_millihz: u32,
    pub bitrate_bps: u32,
    pub codec: CodecId,
    pub min_send_lead_ms: u64,
    /// When true, `reconfigure()` confirms the new revision immediately without waiting for TCP `StreamReady`.
    pub standalone_preconfirmed: bool,
    /// Enables windowed Level 2 Auto-DRS render target scaling + compensating GPU Lanczos2/CAS.
    pub auto_drs: bool,
    /// Spatial upscaling & CAS quality preset used when Auto-DRS scales below 100%.
    pub resample_quality: ResampleQuality,
    /// Lower scale bound in per-mille (`500..=1500`).
    pub auto_drs_min_scale_mille: u16,
    /// Upper scale bound in per-mille (`500..=1500`).
    pub auto_drs_max_scale_mille: u16,
    /// Desktop mode (UX-11): stream this capture while no VR application
    /// is connected and the headset understands desktop content.
    pub desktop: Option<DesktopHostConfig>,
    /// Clips and OBS mirror (RFC-0010): the stable spectator view is drawn
    /// after each published frame while they are on.
    pub streamers: Option<crate::streamers::StreamersLink>,
}

/// Where the frame host finds the desktop capture helper.
#[derive(Clone, Debug)]
pub struct DesktopHostConfig {
    /// `snail-capture` socket (Canal C).
    pub capture_socket: PathBuf,
    /// Shared with the control loop (source list, `DESKTOP_V1` sessions).
    pub link: Arc<DesktopLink>,
}

/// Lowest capture rate while the desktop layer stream runs.
const LAYER_MIN_FPS: u16 = 30;
/// Wait before trying to open the layer encoder again after a failure.
const LAYER_RETRY_INTERVAL: Duration = Duration::from_secs(5);
/// Consecutive layer encode failures before falling back to eye compositing.
const LAYER_MAX_ENCODE_ERRORS: u32 = 3;

/// What the encoder streams.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum HostMode {
    Immersive,
    Desktop {
        source_id: u32,
        stream: (u32, u32),
        refresh_millihz: u32,
    },
}

/// The immersive stream the applier configured; desktop mode returns to it.
#[derive(Clone, Copy, Debug)]
struct ImmersiveTarget {
    eye_width: u32,
    eye_height: u32,
    refresh_millihz: u32,
    bitrate_bps: u32,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct FrameHostReport {
    pub connections: u64,
    pub registered_images: u64,
    pub unregistered_images: u64,
    pub submitted_eyes: u64,
    /// Stale complete `(L, R)` eye pairs dropped during latest-frame IPC drain (`FX-3`).
    pub stale_eye_pairs_dropped: u64,
    pub encoded_frames: u64,
    pub published_frames: u64,
    pub dropped_pre_ready: u64,
    pub dropped_no_pose: u64,
    pub pose_history_fallbacks: u64,
    pub dropped_admission: u64,
    pub dropped_admission_invalid: u64,
    pub dropped_admission_source_changed: u64,
    pub dropped_admission_late: u64,
    pub reconfigurations: u64,
    pub encode_errors: u64,
    /// Bounded capture/IPC→encode & Quest latency distribution recorded by this worker.
    pub e2e_latency: E2eLatencySnapshot,
    /// Latest headset UDP `VideoFeedback` reception health snapshot.
    pub link_feedback: Option<VideoFeedback>,
    /// Auto-DRS scale & sharpness summary recorded during the session.
    pub drs: Option<DrsTelemetrySnapshot>,
    /// Vulkan compute spatial sampling & CAS counters.
    pub sampling: SamplingStats,
    /// Desktop frames encoded (UX-11).
    pub desktop_frames: u64,
    /// Frames encoded for the native desktop layer stream.
    pub layer_frames: u64,
    /// Switches between immersive and desktop streams.
    pub desktop_switches: u64,
    /// SSW motion estimation and field counters (PR-6).
    pub ssw: SswSendStats,
}

enum HostCommand {
    Reconfigure {
        eye_width: u32,
        eye_height: u32,
        refresh_millihz: u32,
        bitrate_bps: u32,
        reply: mpsc::SyncSender<Result<StreamStart, String>>,
    },
    SetBitrate {
        bitrate_bps: u32,
        reply: mpsc::SyncSender<Result<u32, String>>,
    },
    SetDrs {
        auto_enabled: Option<bool>,
        manual_scale_mille: Option<u16>,
        reply: mpsc::SyncSender<Result<ServerFrameFeedbackMsg, String>>,
    },
    SetDrsBounds {
        min_scale_mille: u16,
        max_scale_mille: u16,
        reply: mpsc::SyncSender<Result<ServerFrameFeedbackMsg, String>>,
    },
    SetResample {
        quality: ResampleQuality,
        reply: mpsc::SyncSender<Result<ServerFrameFeedbackMsg, String>>,
    },
    SswRecord {
        action: SswRecordAction,
        reply: mpsc::SyncSender<Result<String, String>>,
    },
}

/// Console/CLI control of the SSW frame recorder (plan PR-4).
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SswRecordAction {
    /// Arm a new recording; replaces a finished or stopped one.
    Start(SswRecordRequest),
    /// End the current recording early (frames already queued are kept).
    Stop,
    /// Report the current recording.
    Status,
}

/// Worker hosting Canal B (`FrameIpc`), [`ZeroCopyVideoSession`], live GPU/encoder resize, and
/// publishing VA-API IDR/P access units into [`LiveVideoMailbox`].
pub struct FrameIpcHostService {
    stop: Arc<AtomicBool>,
    reconfig_tx: mpsc::Sender<HostCommand>,
    report: Arc<Mutex<FrameHostReport>>,
    latency: Arc<Mutex<E2eLatencyHooks>>,
    link_feedback: Arc<Mutex<Option<VideoFeedback>>>,
    thread: Option<JoinHandle<()>>,
}

impl FrameIpcHostService {
    /// Binds `config.frame_socket` inside a private `0700` dir and launches the GPU + encoder worker.
    pub fn start(
        config: FrameHostConfig,
        pose_slot: Arc<LatestPoseInputSlot>,
        mailbox: LiveVideoMailbox,
        controller: Arc<DynamicStreamController>,
    ) -> io::Result<Self> {
        validate_private_socket_parent(&config.frame_socket, "frame ipc socket")?;
        let listener = FrameIpcListener::bind(&config.frame_socket)?;
        listener.set_nonblocking(true)?;

        let stop = Arc::new(AtomicBool::new(false));
        let report = Arc::new(Mutex::new(FrameHostReport::default()));
        let latency = Arc::new(Mutex::new(E2eLatencyHooks::default()));
        let link_feedback = Arc::new(Mutex::new(None));
        let (reconfig_tx, reconfig_rx) = mpsc::channel::<HostCommand>();
        let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<(), io::Error>>(1);

        let worker_stop = stop.clone();
        let worker_report = report.clone();
        let worker_latency = latency.clone();
        let thread = thread::Builder::new()
            .name("snailxr-frame-host".into())
            .spawn(move || {
                run_frame_host_worker(
                    config,
                    listener,
                    pose_slot,
                    mailbox,
                    controller,
                    reconfig_rx,
                    worker_stop,
                    worker_report,
                    worker_latency,
                    ready_tx,
                );
            })?;

        match ready_rx.recv() {
            Ok(Ok(())) => Ok(Self {
                stop,
                reconfig_tx,
                report,
                latency,
                link_feedback,
                thread: Some(thread),
            }),
            Ok(Err(err)) => {
                stop.store(true, Ordering::Release);
                let _ = thread.join();
                Err(err)
            }
            Err(_) => {
                stop.store(true, Ordering::Release);
                let _ = thread.join();
                Err(io::Error::other("frame host worker died during startup"))
            }
        }
    }

    /// Triggers a live GPU + VA-API resize and pushes updated `ServerFrameFeedbackMsg` to `snail-vrclient`,
    /// returning the [`StreamStart`] that must be transmitted to Quest (when paired with TCP control).
    pub fn reconfigure(
        &self,
        eye_width: u32,
        eye_height: u32,
        refresh_millihz: u32,
        bitrate_bps: u32,
    ) -> Result<StreamStart, String> {
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        self.reconfig_tx
            .send(HostCommand::Reconfigure {
                eye_width,
                eye_height,
                refresh_millihz,
                bitrate_bps,
                reply: reply_tx,
            })
            .map_err(|_| "frame host worker has stopped".to_string())?;
        reply_rx
            .recv_timeout(Duration::from_secs(5))
            .map_err(|_| "timed out waiting for frame host reconfigure".to_string())?
    }

    /// Updates VA-API encoder target bitrate dynamically without tearing down the stream or VA surfaces.
    pub fn set_bitrate_bps(&self, bitrate_bps: u32) -> Result<u32, String> {
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        self.reconfig_tx
            .send(HostCommand::SetBitrate {
                bitrate_bps,
                reply: reply_tx,
            })
            .map_err(|_| "frame host worker has stopped".to_string())?;
        reply_rx
            .recv_timeout(Duration::from_secs(5))
            .map_err(|_| "timed out waiting for frame host bitrate update".to_string())?
    }

    /// Toggles automatic DRS evaluation and/or applies an explicit manual render scale in per-mille
    /// (`500..=1500`) without restarting the VA-API encoder or Quest video stream.
    pub fn set_drs_control(
        &self,
        auto_enabled: Option<bool>,
        manual_scale_mille: Option<u16>,
    ) -> Result<ServerFrameFeedbackMsg, String> {
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        self.reconfig_tx
            .send(HostCommand::SetDrs {
                auto_enabled,
                manual_scale_mille,
                reply: reply_tx,
            })
            .map_err(|_| "frame host worker has stopped".to_string())?;
        reply_rx
            .recv_timeout(Duration::from_secs(5))
            .map_err(|_| "timed out waiting for DRS control update".to_string())?
    }

    /// Changes the Auto-DRS bounds (per-mille, `500..=1500`) live. The current scale is
    /// clamped into them and the paused/automatic state is kept.
    pub fn set_drs_bounds(
        &self,
        min_scale_mille: u16,
        max_scale_mille: u16,
    ) -> Result<ServerFrameFeedbackMsg, String> {
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        self.reconfig_tx
            .send(HostCommand::SetDrsBounds {
                min_scale_mille,
                max_scale_mille,
                reply: reply_tx,
            })
            .map_err(|_| "frame host worker has stopped".to_string())?;
        reply_rx
            .recv_timeout(Duration::from_secs(5))
            .map_err(|_| "timed out waiting for DRS bounds update".to_string())?
    }

    /// Switches the resampling filter live, at the current render scale.
    pub fn set_resample_quality(
        &self,
        quality: ResampleQuality,
    ) -> Result<ServerFrameFeedbackMsg, String> {
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        self.reconfig_tx
            .send(HostCommand::SetResample {
                quality,
                reply: reply_tx,
            })
            .map_err(|_| "frame host worker has stopped".to_string())?;
        reply_rx
            .recv_timeout(Duration::from_secs(5))
            .map_err(|_| "timed out waiting for resample update".to_string())?
    }

    /// Starts, stops or reports the SSW frame recorder; the reply is the
    /// line to show the operator.
    pub fn ssw_record(&self, action: SswRecordAction) -> Result<String, String> {
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        self.reconfig_tx
            .send(HostCommand::SswRecord {
                action,
                reply: reply_tx,
            })
            .map_err(|_| "frame host worker has stopped".to_string())?;
        reply_rx
            .recv_timeout(Duration::from_secs(5))
            .map_err(|_| "timed out waiting for the SSW recorder".to_string())?
    }

    /// Returns the shared multi-stage [`E2eLatencyHooks`] handle for coordinated telemetry updates.
    pub fn shared_latency(&self) -> Arc<Mutex<E2eLatencyHooks>> {
        Arc::clone(&self.latency)
    }

    /// Returns the shared slot updated whenever Quest reports live `VideoFeedback`.
    pub fn shared_link_feedback(&self) -> Arc<Mutex<Option<VideoFeedback>>> {
        Arc::clone(&self.link_feedback)
    }

    pub fn report(&self) -> FrameHostReport {
        let mut snap = *self.report.lock().expect("frame host report lock");
        if let Ok(lat) = self.latency.lock() {
            snap.e2e_latency = lat.snapshot();
        }
        if let Ok(fb) = self.link_feedback.lock() {
            snap.link_feedback = *fb;
        }
        snap
    }

    pub fn shutdown(mut self) -> io::Result<FrameHostReport> {
        self.stop_worker();
        Ok(self.report())
    }

    fn stop_worker(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for FrameIpcHostService {
    fn drop(&mut self) {
        self.stop_worker();
    }
}

/// Filters startup warmup frames and CPU/loading stalls (`> 3x` frame budget)
/// so transient `WaitGetPoses`/`Submit` gaps do not collapse Auto-DRS resolution.
struct DrsSampleFilter {
    warmup_frames_remaining: u32,
    settle_frames_remaining: u32,
    outlier_logs_remaining: u8,
}

impl DrsSampleFilter {
    fn for_refresh_rate_millihz(refresh_millihz: u32) -> Self {
        let fps = (refresh_millihz / 1_000).clamp(30, 120);
        Self {
            warmup_frames_remaining: fps.saturating_mul(3),
            settle_frames_remaining: 0,
            outlier_logs_remaining: 8,
        }
    }

    fn reset_warmup(&mut self, refresh_millihz: u32) {
        let fps = (refresh_millihz / 1_000).clamp(30, 120);
        self.warmup_frames_remaining = fps.saturating_mul(3);
        self.settle_frames_remaining = 0;
    }

    fn accept(
        &mut self,
        controller: &mut AutoDrsController,
        sample: DrsBudgetSample,
        inter_frame_gap_ns: Option<u64>,
    ) -> bool {
        let budget_ns = controller.config().frame_budget_ns;
        if self.warmup_frames_remaining > 0 {
            self.warmup_frames_remaining -= 1;
            if self.warmup_frames_remaining == 0 {
                controller.discard_current_window();
            }
            return false;
        }
        let stall_threshold_ns = budget_ns.saturating_mul(3);
        let work_outlier = sample.work_ns > stall_threshold_ns;
        let gap_outlier = inter_frame_gap_ns.is_some_and(|gap| gap > stall_threshold_ns);
        if work_outlier || gap_outlier {
            controller.discard_current_window();
            self.settle_frames_remaining = controller.config().window_frames as u32;
            if self.outlier_logs_remaining > 0 {
                self.outlier_logs_remaining -= 1;
                println!(
                    "AUTO-DRS ignored loading outlier (work_ns={} gap_ns={:?} budget_ns={})",
                    sample.work_ns, inter_frame_gap_ns, budget_ns
                );
            }
            return false;
        }
        if self.settle_frames_remaining > 0 {
            self.settle_frames_remaining -= 1;
            return false;
        }
        true
    }
}

struct HostDrsState {
    controller: AutoDrsController,
    telemetry: DrsTelemetry,
    sink: NoopRenderTargetSink,
    quality: ResampleQuality,
    /// Target scale to apply whenever Auto-DRS is disabled.
    manual_scale: RenderScaleMille,
    min_scale: RenderScaleMille,
    max_scale: RenderScaleMille,
    refresh_millihz: u32,
    sample_filter: DrsSampleFilter,
    /// SSW game pacing (plan PR-9); shares the render-work samples.
    pacing: crate::ssw_pacing::SswPacing,
}

/// Auto-DRS controller for `refresh_millihz` with the given bounds, starting
/// at `initial` (100 % when `None`) clamped into them.
fn build_drs_controller(
    refresh_millihz: u32,
    min_scale: RenderScaleMille,
    max_scale: RenderScaleMille,
    initial: Option<RenderScaleMille>,
) -> Result<AutoDrsController, String> {
    if min_scale > max_scale {
        return Err(format!(
            "Auto-DRS minimum {}‰ is above the maximum {}‰",
            min_scale.get(),
            max_scale.get()
        ));
    }
    let mut drs_cfg =
        AutoDrsConfig::for_refresh_rate_millihz(refresh_millihz).map_err(|e| e.to_string())?;
    drs_cfg.min_scale = min_scale;
    drs_cfg.max_scale = max_scale;
    drs_cfg.initial_scale = initial
        .unwrap_or(drs_cfg.initial_scale)
        .clamp(min_scale, max_scale);
    AutoDrsController::new(drs_cfg).map_err(|e| e.to_string())
}

impl HostDrsState {
    fn new(config: &FrameHostConfig) -> Result<Self, String> {
        let min_scale =
            RenderScaleMille::new(config.auto_drs_min_scale_mille).map_err(|e| e.to_string())?;
        let max_scale =
            RenderScaleMille::new(config.auto_drs_max_scale_mille).map_err(|e| e.to_string())?;
        let mut controller =
            build_drs_controller(config.refresh_millihz, min_scale, max_scale, None)?;
        controller.set_paused(!config.auto_drs);
        let initial_scale = controller.current_scale();
        Ok(Self {
            controller,
            telemetry: DrsTelemetry::new(initial_scale.get()),
            sink: NoopRenderTargetSink::new(config.initial_eye_width, config.initial_eye_height),
            quality: config.resample_quality,
            manual_scale: initial_scale,
            min_scale,
            max_scale,
            refresh_millihz: config.refresh_millihz,
            sample_filter: DrsSampleFilter::for_refresh_rate_millihz(config.refresh_millihz),
            pacing: crate::ssw_pacing::SswPacing::new(config.refresh_millihz),
        })
    }

    /// SSW mode (setting 15 wire index) and whether the headset
    /// synthesizes; updates the divisor sent to `snail-vrclient` and returns
    /// whether it changed.
    fn set_ssw_mode(
        &mut self,
        mode_index: u8,
        headset_synthesizes: bool,
        stream_ctrl: &DynamicStreamController,
    ) -> bool {
        if let Some(change) = self.pacing.set_mode(mode_index, headset_synthesizes) {
            apply_pacing_change(change, stream_ctrl);
            true
        } else {
            false
        }
    }

    fn on_client_connected(&mut self, stream_ctrl: &DynamicStreamController) {
        self.controller.discard_current_window();
        self.sample_filter.reset_warmup(self.refresh_millihz);
        if let Some(change) = self.pacing.on_client_connected() {
            apply_pacing_change(change, stream_ctrl);
        }
    }

    fn rebase(
        &mut self,
        eye_width: u32,
        eye_height: u32,
        refresh_millihz: u32,
        reset_manual_scale: bool,
        stream_ctrl: &DynamicStreamController,
    ) -> Result<(), String> {
        let was_paused = self.controller.is_paused();
        let initial = if reset_manual_scale {
            None
        } else if was_paused {
            Some(self.manual_scale.clamp(self.min_scale, self.max_scale))
        } else {
            None
        };
        let mut controller =
            build_drs_controller(refresh_millihz, self.min_scale, self.max_scale, initial)?;
        controller.set_paused(was_paused);
        if reset_manual_scale {
            self.manual_scale = controller.current_scale();
        }
        self.telemetry = DrsTelemetry::new(controller.current_scale().get());
        self.controller = controller;
        self.sink = NoopRenderTargetSink::new(eye_width, eye_height);
        self.refresh_millihz = refresh_millihz;
        self.sample_filter.reset_warmup(refresh_millihz);
        if let Some(change) = self.pacing.set_refresh(refresh_millihz) {
            apply_pacing_change(change, stream_ctrl);
        }
        Ok(())
    }

    /// New Auto-DRS bounds without restarting the stream. Keeps the paused
    /// state and the current scale, clamped into the new bounds.
    fn set_bounds(&mut self, min_mille: u16, max_mille: u16) -> Result<(), String> {
        let min_scale = RenderScaleMille::new(min_mille).map_err(|e| e.to_string())?;
        let max_scale = RenderScaleMille::new(max_mille).map_err(|e| e.to_string())?;
        let was_paused = self.controller.is_paused();
        let current = self.controller.current_scale();
        let mut controller =
            build_drs_controller(self.refresh_millihz, min_scale, max_scale, Some(current))?;
        controller.set_paused(was_paused);
        self.telemetry = DrsTelemetry::new(controller.current_scale().get());
        self.controller = controller;
        self.manual_scale = self.manual_scale.clamp(min_scale, max_scale);
        self.min_scale = min_scale;
        self.max_scale = max_scale;
        Ok(())
    }

    /// Sets a fixed manual render scale and pauses Auto-DRS.
    fn set_manual_scale(
        &mut self,
        scale_raw: u16,
    ) -> Result<(RenderScaleMille, SamplingRecommendation), String> {
        let scale = RenderScaleMille::new(scale_raw).map_err(|e| e.to_string())?;
        self.controller
            .set_manual_scale(scale)
            .map_err(|e| e.to_string())?;
        self.manual_scale = scale;
        self.controller.set_paused(true);
        Ok((scale, self.controller.sampling_recommendation()))
    }

    /// Enables or disables Auto-DRS. Disabling restores the user's target
    /// manual scale instead of leaving the stream stuck at a lowered DRS scale.
    fn set_auto_enabled(
        &mut self,
        enabled: bool,
    ) -> Result<(RenderScaleMille, SamplingRecommendation), String> {
        self.controller.set_paused(!enabled);
        let scale = if enabled {
            self.controller.discard_current_window();
            self.controller.current_scale()
        } else {
            let target = self.manual_scale.clamp(self.min_scale, self.max_scale);
            self.controller
                .set_manual_scale(target)
                .map_err(|e| e.to_string())?;
            target
        };
        Ok((scale, self.controller.sampling_recommendation()))
    }

    #[allow(clippy::too_many_arguments)]
    fn apply_scale(
        &mut self,
        scale: RenderScaleMille,
        sampling: SamplingRecommendation,
        session: &mut ZeroCopyVideoSession,
        stream_ctrl: &DynamicStreamController,
        conn: Option<&FrameIpcServerConn>,
        dropped_late_frames: u64,
    ) -> ServerFrameFeedbackMsg {
        let (base_w, base_h) = self.sink.base_render_size();
        let (raw_w, raw_h) = if scale.get() == 1_000 {
            (base_w, base_h)
        } else {
            scale.apply_to_dimensions(base_w, base_h, 8)
        };
        let target_w = raw_w.max(64);
        let target_h = raw_h.max(64);
        self.sink
            .apply_recommended_render_size(RenderTargetGeometry {
                base_width: base_w,
                base_height: base_h,
                target_width: target_w,
                target_height: target_h,
                scale_mille: scale.get(),
                sharpness_mille: sampling.sharpness_mille,
                mip_lod_bias_mille: sampling.mip_lod_bias_mille,
            });
        session.set_sampling(sampling.filter, self.quality, sampling.sharpness_mille);
        let fb = stream_ctrl.set_recommended_render_target(
            target_w,
            target_h,
            sampling.sharpness_mille,
            sampling.mip_lod_bias_mille,
            0,
            dropped_late_frames,
        );
        if let Some(c) = conn {
            let _ = send_feedback_with_retry(c, fb);
        }
        fb
    }

    fn observe_frame(
        &mut self,
        feedback: RenderTimingFeedback,
        inter_frame_gap_ns: Option<u64>,
        session: &mut ZeroCopyVideoSession,
        stream_ctrl: &DynamicStreamController,
        conn: Option<&FrameIpcServerConn>,
        dropped_late_frames: u64,
    ) {
        let raw_work_ns = feedback.effective_work_ns();
        let drs_scale =
            (!self.controller.is_paused()).then(|| self.controller.current_scale().get());
        if let Some(change) = self.pacing.observe_frame(
            raw_work_ns,
            inter_frame_gap_ns,
            drs_scale,
            (self.min_scale.get(), self.max_scale.get()),
        ) {
            apply_pacing_change(change, stream_ctrl);
        }
        if self.controller.is_paused() {
            return;
        }
        // In `locked_half` a game frame has two refreshes of budget and
        // expected inter-frame interval.
        let work_ns = self.pacing.drs_work_ns(raw_work_ns);
        let paced_gap_ns = inter_frame_gap_ns.map(|gap| self.pacing.drs_work_ns(gap));
        let budget_ns = self.controller.config().frame_budget_ns;
        let sample = DrsBudgetSample::new(work_ns, feedback.deadline_missed || work_ns > budget_ns);
        if !self
            .sample_filter
            .accept(&mut self.controller, sample, paced_gap_ns)
        {
            return;
        }
        let Some(event) = self.controller.observe(sample) else {
            return;
        };
        self.telemetry.record_window(
            matches!(event.classification, WindowClassification::Overloaded),
            matches!(event.classification, WindowClassification::UnderBudget),
            matches!(event.action, DrsAction::DecreaseScale),
            matches!(event.action, DrsAction::IncreaseScale),
            event.scale_after.get(),
            event.sampling.sharpness_mille,
            event.p95_usage_ppm,
        );
        if event.scale_after != event.scale_before {
            let fb = self.apply_scale(
                event.scale_after,
                event.sampling,
                session,
                stream_ctrl,
                conn,
                dropped_late_frames,
            );
            println!(
                "AUTO-DRS scale={}‰ ({}x{} per eye) filter={} sharpness={}‰ (reason={})",
                event.scale_after.get(),
                fb.recommended_eye_width,
                fb.recommended_eye_height,
                event.sampling.filter.as_str(),
                event.sampling.sharpness_mille,
                event.reason.as_str()
            );
        }
    }
}

fn apply_pacing_change(
    change: crate::ssw_pacing::PacingChange,
    stream_ctrl: &DynamicStreamController,
) {
    stream_ctrl.set_pace_divisor(change.divisor);
    println!(
        "SSW pacing: game at 1/{} of the display rate{}",
        change.divisor,
        if change.divisor == 2 {
            " (locked_half: the headset synthesizes every other refresh)"
        } else {
            ""
        }
    );
}

#[derive(Default)]
struct HostCompositorState {
    visuals: CompositorVisualsMsg,
    overlays: [Option<OverlayLayerMsg>; MAX_COMPOSITOR_OVERLAY_SLOTS],
    last_eyes: Option<(SubmitEyeMsg, SubmitEyeMsg)>,
    last_eye_at: Option<Instant>,
    last_idle_encode_at: Option<Instant>,
    dirty: bool,
}

impl HostCompositorState {
    fn has_active_layers(&self) -> bool {
        self.visuals.has_active_layer()
            || self
                .overlays
                .iter()
                .flatten()
                .any(|o| o.visible && o.image_id != 0 && o.color_rgba[3] > 0.001)
    }

    fn build_render_params(
        &self,
        hmd_pose: &Pose,
        ctrls: &[TouchPlusControllerState; 2],
        has_scene_eyes: bool,
    ) -> CompositorRenderParams {
        let mut active: Vec<&OverlayLayerMsg> = self
            .overlays
            .iter()
            .flatten()
            .filter(|o| o.visible && o.image_id != 0 && o.color_rgba[3] > 0.001)
            .collect();
        active.sort_by_key(|o| (o.sort_order, o.slot));
        let overlays = active
            .into_iter()
            .take(MAX_COMPOSITOR_OVERLAY_SLOTS)
            .map(|o| resolve_overlay_quad(o, hmd_pose, ctrls))
            .collect();

        CompositorRenderParams {
            has_scene_eyes,
            scene_fade_rgba: self.visuals.scene_fade_rgba,
            bg_fade_rgba: self.visuals.bg_fade_rgba,
            grid_alpha: self.visuals.grid_alpha,
            hmd_pos: hmd_pose.position,
            hmd_quat: hmd_pose.orientation,
            skybox_image_ids: self.visuals.skybox_image_ids,
            skybox_count: self.visuals.skybox_count,
            overlays,
            ..CompositorRenderParams::default()
        }
    }
}

fn rotate_vec_quat(q: [f32; 4], v: [f32; 3]) -> [f32; 3] {
    let norm = (q[0] * q[0] + q[1] * q[1] + q[2] * q[2] + q[3] * q[3]).sqrt();
    let [x, y, z, w] = if norm.is_finite() && norm > 1e-6 {
        [q[0] / norm, q[1] / norm, q[2] / norm, q[3] / norm]
    } else {
        [0.0, 0.0, 0.0, 1.0]
    };
    let dot_uv = x * v[0] + y * v[1] + z * v[2];
    let dot_uu = x * x + y * y + z * z;
    let cross = [
        y * v[2] - z * v[1],
        z * v[0] - x * v[2],
        x * v[1] - y * v[0],
    ];
    let scale_u = 2.0 * dot_uv;
    let scale_v = w * w - dot_uu;
    let scale_c = 2.0 * w;
    [
        scale_u * x + scale_v * v[0] + scale_c * cross[0],
        scale_u * y + scale_v * v[1] + scale_c * cross[1],
        scale_u * z + scale_v * v[2] + scale_c * cross[2],
    ]
}

fn mul_quat(a: [f32; 4], b: [f32; 4]) -> [f32; 4] {
    let out = [
        a[3] * b[0] + a[0] * b[3] + a[1] * b[2] - a[2] * b[1],
        a[3] * b[1] - a[0] * b[2] + a[1] * b[3] + a[2] * b[0],
        a[3] * b[2] + a[0] * b[1] - a[1] * b[0] + a[2] * b[3],
        a[3] * b[3] - a[0] * b[0] - a[1] * b[1] - a[2] * b[2],
    ];
    let norm = (out[0] * out[0] + out[1] * out[1] + out[2] * out[2] + out[3] * out[3]).sqrt();
    if norm.is_finite() && norm > 1e-6 {
        [out[0] / norm, out[1] / norm, out[2] / norm, out[3] / norm]
    } else {
        [0.0, 0.0, 0.0, 1.0]
    }
}

fn resolve_overlay_quad(
    msg: &OverlayLayerMsg,
    hmd_pose: &Pose,
    ctrls: &[TouchPlusControllerState; 2],
) -> OverlayRenderQuad {
    let (anchor_pos, anchor_quat) = match msg.transform_mode {
        OVERLAY_TRANSFORM_ABSOLUTE_SEATED => ([0.0, 1.6, 0.0], [0.0, 0.0, 0.0, 1.0]),
        OVERLAY_TRANSFORM_HEAD_RELATIVE => (hmd_pose.position, hmd_pose.orientation),
        OVERLAY_TRANSFORM_LEFT_CONTROLLER if ctrls[0].connected => (
            ctrls[0].sample.pose.position,
            ctrls[0].sample.pose.orientation,
        ),
        OVERLAY_TRANSFORM_RIGHT_CONTROLLER if ctrls[1].connected => (
            ctrls[1].sample.pose.position,
            ctrls[1].sample.pose.orientation,
        ),
        OVERLAY_TRANSFORM_LEFT_CONTROLLER | OVERLAY_TRANSFORM_RIGHT_CONTROLLER => {
            (hmd_pose.position, hmd_pose.orientation)
        }
        _ => ([0.0, 0.0, 0.0], [0.0, 0.0, 0.0, 1.0]),
    };

    let rot_off = rotate_vec_quat(anchor_quat, msg.position);
    let center = [
        anchor_pos[0] + rot_off[0],
        anchor_pos[1] + rot_off[1],
        anchor_pos[2] + rot_off[2],
    ];
    let world_quat = mul_quat(anchor_quat, msg.orientation);
    let right = rotate_vec_quat(world_quat, [1.0, 0.0, 0.0]);
    let up = rotate_vec_quat(world_quat, [0.0, 1.0, 0.0]);
    let normal = rotate_vec_quat(world_quat, [0.0, 0.0, 1.0]);
    let half_w = (msg.width_meters * 0.5).max(0.005);
    let half_h = (half_w * msg.texel_aspect).max(0.005);

    OverlayRenderQuad {
        image_id: msg.image_id,
        center,
        u_axis: right.map(|c| c / half_w),
        v_axis: up.map(|c| c / half_h),
        normal,
        color_rgba: msg.color_rgba,
        uv_bounds: msg.uv_bounds,
        opaque: false,
        foreign_queue: false,
        cursor: None,
    }
}

fn resolve_desktop_overlay_quad(
    overlay: &DesktopOverlayState,
    frame: &DesktopFrame,
) -> OverlayRenderQuad {
    let right = rotate_vec_quat(overlay.orientation, [1.0, 0.0, 0.0]);
    let up = rotate_vec_quat(overlay.orientation, [0.0, 1.0, 0.0]);
    let normal = rotate_vec_quat(overlay.orientation, [0.0, 0.0, 1.0]);
    let half_w = (overlay.size[0] * 0.5).max(0.025);
    let half_h = (overlay.size[1] * 0.5).max(0.025);
    OverlayRenderQuad {
        image_id: frame.compose.image_id,
        center: overlay.position,
        u_axis: right.map(|c| c / half_w),
        v_axis: up.map(|c| c / half_h),
        normal,
        color_rgba: [1.0, 1.0, 1.0, 1.0],
        uv_bounds: frame.compose.source_uv,
        opaque: true,
        foreign_queue: true,
        cursor: frame.compose.cursor,
    }
}

fn append_desktop_overlay(params: &mut CompositorRenderParams, quad: OverlayRenderQuad) {
    // Keep slot 3 free for the KMS cursor plane when present (3 overlays max).
    if params.overlays.len() >= 3 {
        params.overlays.truncate(2);
    }
    params.overlays.push(quad);
}

fn read_raw_rgba_fd(fd: OwnedFd, expected_len: u64) -> io::Result<Vec<u8>> {
    if expected_len == 0 || expected_len > MAX_RAW_UPLOAD_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "raw RGBA payload size out of bounds",
        ));
    }
    let mut file = std::fs::File::from(fd);
    let actual_len = file.metadata()?.len();
    if actual_len != expected_len {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "raw RGBA memfd length mismatch",
        ));
    }
    let mut buf = vec![0_u8; expected_len as usize];
    file.seek(SeekFrom::Start(0))?;
    file.read_exact(&mut buf)?;
    Ok(buf)
}

const POSE_HISTORY_LEN: usize = 128;

fn latest_pose_in_history(
    pose_history: &[Option<PoseUpdate>; POSE_HISTORY_LEN],
) -> Option<PoseUpdate> {
    pose_history
        .iter()
        .flatten()
        .max_by_key(|p| p.sequence)
        .copied()
}

fn lookup_render_pose(
    pose_history: &[Option<PoseUpdate>; POSE_HISTORY_LEN],
    pose_sequence: u32,
    slot_lookup: impl FnOnce(u32) -> Option<PoseUpdate>,
) -> (Option<PoseUpdate>, bool) {
    if pose_sequence == 0 {
        // Zero indicates WaitGetPoses delivered Identity before tracking arrived; never stamp
        // an Identity frame with a newer moving headset orientation (breaks Quest ATW delta).
        let neutral = latest_pose_in_history(pose_history).map(|mut base| {
            base.sequence = 0;
            base.head.pose = Pose::IDENTITY;
            base
        });
        return (neutral, false);
    }
    if let Some(exact) = pose_history
        .iter()
        .flatten()
        .rfind(|p| p.sequence == pose_sequence)
        .copied()
    {
        return (Some(exact), false);
    }
    // The game may have fetched a pose published after this thread's last
    // sample (it is busy encoding between samples). Stamping the frame with a
    // different pose than the one rendered breaks the headset's reprojection
    // delta and shows up as shaking during fast head turns.
    if let Some(exact) = slot_lookup(pose_sequence) {
        return (Some(exact), false);
    }
    match latest_pose_in_history(pose_history) {
        Some(fallback) => (Some(fallback), true),
        None => (None, false),
    }
}

#[allow(clippy::too_many_arguments)]
fn run_frame_host_worker(
    config: FrameHostConfig,
    listener: FrameIpcListener,
    pose_slot: Arc<LatestPoseInputSlot>,
    mailbox: LiveVideoMailbox,
    controller: Arc<DynamicStreamController>,
    reconfig_rx: mpsc::Receiver<HostCommand>,
    stop: Arc<AtomicBool>,
    report: Arc<Mutex<FrameHostReport>>,
    latency: Arc<Mutex<E2eLatencyHooks>>,
    ready_tx: mpsc::SyncSender<Result<(), io::Error>>,
) {
    let mut drs = match HostDrsState::new(&config) {
        Ok(d) => d,
        Err(err) => {
            let _ = ready_tx.send(Err(io::Error::other(format!("Auto-DRS init: {err}"))));
            return;
        }
    };
    let gpu = match GpuDevice::create_external() {
        Ok(gpu) => gpu,
        Err(err) => {
            let _ = ready_tx.send(Err(io::Error::other(format!(
                "Vulkan external init: {err}"
            ))));
            return;
        }
    };
    let initial_vaapi_codec = match vaapi_codec_for(config.codec) {
        Ok(c) => c,
        Err(err) => {
            let _ = ready_tx.send(Err(io::Error::other(err)));
            return;
        }
    };
    let sbs_w = config.initial_eye_width.saturating_mul(2);
    let fps = (config.refresh_millihz / 1_000).max(30);
    let mut session = match ZeroCopyVideoSession::open_with_codec(
        &gpu,
        &config.render_node,
        initial_vaapi_codec,
        sbs_w,
        config.initial_eye_height,
        fps,
        config.bitrate_bps,
    ) {
        Ok(s) => s,
        Err(err) => {
            let _ = ready_tx.send(Err(io::Error::other(format!(
                "hardware encode open: {err}"
            ))));
            return;
        }
    };
    let initial_scale = drs.controller.current_scale();
    let initial_rec = drs.controller.sampling_recommendation();
    drs.apply_scale(
        initial_scale,
        initial_rec,
        &mut session,
        &controller,
        None,
        0,
    );
    if let Ok(mut guard) = report.lock() {
        guard.drs = Some(drs.telemetry.snapshot());
    }
    let _ = ready_tx.send(Ok(()));
    eprintln!(
        "snail-server: {:?} {:?} zero-copy encoder ready {}x{}@{}fps bitrate={}Mbps (profile={})",
        session.backend_kind(),
        session.codec(),
        sbs_w,
        config.initial_eye_height,
        fps,
        config.bitrate_bps / 1_000_000,
        session.profile_name(),
    );

    let mut conn: Option<FrameIpcServerConn> = None;
    let mut pending_left: Option<(SubmitEyeMsg, Option<OwnedFd>)> = None;
    let mut pending_right: Option<(SubmitEyeMsg, Option<OwnedFd>)> = None;
    let mut pose_history: [Option<PoseUpdate>; POSE_HISTORY_LEN] = [None; POSE_HISTORY_LEN];
    let mut pose_hist_idx = 0_usize;
    let mut controllers_latest = [TouchPlusControllerState::DISCONNECTED; 2];
    let mut next_frame_num = 1_u64;
    let mut dropped_late_frames = 0_u64;
    let mut last_confirmed_rev: Option<u32> = None;
    let mut last_published_frame: Option<FrameId> = None;
    let mut last_submit_at: Option<Instant> = None;
    let mut comp_state = HostCompositorState::default();
    let mut desktop = config.desktop.as_ref().map(|desktop| {
        DesktopCapture::new(desktop.capture_socket.clone(), Arc::clone(&desktop.link))
    });
    let mut mode = HostMode::Immersive;
    let mut immersive = ImmersiveTarget {
        eye_width: config.initial_eye_width,
        eye_height: config.initial_eye_height,
        refresh_millihz: config.refresh_millihz,
        bitrate_bps: config.bitrate_bps,
    };
    let mut last_desktop: Option<DesktopFrame> = None;
    let mut desktop_dirty = false;
    let mut desktop_bitrate_bps = config
        .desktop
        .as_ref()
        .map_or(snail_protocol::DESKTOP_BITRATE_DEFAULT_KBPS, |d| {
            d.link.video_settings().bitrate_kbps
        })
        .saturating_mul(1_000);
    // Native desktop layer (`DESKTOP_LAYER_V1`): its own encoder while the
    // headset shows the in-VR desktop on a layer of its own.
    let mut layer: Option<LayerEncoder> = None;
    let mut layer_revision = 0_u32;
    let mut layer_session_gen = 0_u64;
    let mut layer_dirty = false;
    let mut layer_idr = false;
    let mut layer_encode_errors = 0_u32;
    let mut layer_retry_after: Option<Instant> = None;
    let mut last_pose_gen: Option<snail_core::ReferenceSpaceGeneration> = None;
    let mut last_pose_session: Option<snail_core::SessionId> = None;
    let mut last_desktop_fail_pose_seq: Option<u32> = None;
    let mut last_desktop_fail_at: Option<Instant> = None;
    let mut synced_refresh_millihz = config.refresh_millihz;
    let mut ssw_recorder: Option<SswRecorder> = None;
    let mut spectator = config.streamers.clone().map(|link| {
        crate::streamers::spectator::SpectatorHost::new(
            gpu.clone(),
            config.render_node.clone(),
            link,
        )
    });
    let mut ssw = HostSsw::default();

    while !stop.load(Ordering::Acquire) {
        // 1. Sample latest pose into bounded ring cache for render_pose provenance lookup.
        if let Ok((SlotSnapshot::Sample(pose), ctrls)) = pose_slot.try_snapshot() {
            controllers_latest = ctrls;
            let space_changed =
                last_pose_gen.is_some_and(|prev| prev != pose.reference_space_generation);
            let session_changed = last_pose_session.is_some_and(|prev| prev != pose.session_id);
            if space_changed || session_changed {
                pose_history.fill(None);
                pose_hist_idx = 0;
                if space_changed {
                    last_desktop_fail_pose_seq = None;
                    last_desktop_fail_at = None;
                    mailbox.request_idr();
                    desktop_dirty |= last_desktop.is_some();
                }
            }
            last_pose_gen = Some(pose.reference_space_generation);
            last_pose_session = Some(pose.session_id);
            let same_seq = pose_history
                .iter()
                .flatten()
                .any(|p| p.sequence == pose.sequence && p.session_id == pose.session_id);
            if !same_seq {
                pose_history[pose_hist_idx] = Some(pose);
                pose_hist_idx = (pose_hist_idx + 1) % pose_history.len();
            }
        }

        // 2. Apply any requested live stream/render resolution reconfigure or DRS command.
        while let Ok(cmd) = reconfig_rx.try_recv() {
            match cmd {
                HostCommand::Reconfigure {
                    eye_width,
                    eye_height,
                    refresh_millihz,
                    bitrate_bps,
                    reply,
                } => {
                    immersive = ImmersiveTarget {
                        eye_width,
                        eye_height,
                        refresh_millihz,
                        bitrate_bps,
                    };
                    if let HostMode::Desktop {
                        source_id, stream, ..
                    } = mode
                    {
                        // Shown when the next VR application connects; the
                        // desktop stream follows the new rate, clamped to
                        // the headset's negotiated refresh ceiling.
                        let refresh = desktop_refresh(
                            controller.effective_refresh_millihz(refresh_millihz),
                            desktop.as_ref(),
                        );
                        let res = apply_reconfigure(
                            &mut session,
                            &controller,
                            stream.0 / 2,
                            stream.1,
                            refresh,
                            desktop_bitrate_bps,
                            FrameId::new(next_frame_num),
                            config.standalone_preconfirmed,
                            StreamContent::Desktop { source_id },
                        );
                        if res.is_ok() {
                            mode = HostMode::Desktop {
                                source_id,
                                stream,
                                refresh_millihz: refresh,
                            };
                            synced_refresh_millihz = refresh;
                            last_published_frame = None;
                            desktop_dirty = true;
                            mailbox.request_idr();
                            session.set_sampling(SamplingFilter::Bypass, drs.quality, 0);
                        }
                        let _ = reply.send(res);
                        continue;
                    }
                    let next_fid = FrameId::new(next_frame_num);
                    let effective_refresh = controller.effective_refresh_millihz(refresh_millihz);
                    let res = apply_reconfigure(
                        &mut session,
                        &controller,
                        eye_width,
                        eye_height,
                        refresh_millihz,
                        bitrate_bps,
                        next_fid,
                        config.standalone_preconfirmed,
                        StreamContent::Immersive,
                    );
                    if res.is_ok() {
                        synced_refresh_millihz = effective_refresh;
                        last_published_frame = None;
                        mailbox.request_idr();
                        let _ = drs.rebase(
                            eye_width,
                            eye_height,
                            effective_refresh,
                            true,
                            &controller,
                        );
                        let scale = drs.controller.current_scale();
                        let rec = drs.controller.sampling_recommendation();
                        drs.apply_scale(
                            scale,
                            rec,
                            &mut session,
                            &controller,
                            conn.as_ref(),
                            dropped_late_frames,
                        );
                        if let Ok(mut guard) = report.lock() {
                            guard.reconfigurations = guard.reconfigurations.saturating_add(1);
                            guard.drs = Some(drs.telemetry.snapshot());
                        }
                    }
                    let _ = reply.send(res);
                }
                HostCommand::SetBitrate { bitrate_bps, reply } => {
                    immersive.bitrate_bps = bitrate_bps;
                    let res = if matches!(mode, HostMode::Desktop { .. }) {
                        // Standalone desktop mode uses its own bitrate (setting 23);
                        // keep `immersive.bitrate_bps` updated for when VR resumes.
                        Ok(bitrate_bps)
                    } else {
                        session.set_bitrate_bps(bitrate_bps).and_then(|()| {
                            let applied = session.bitrate_bps();
                            controller.set_bitrate_bps(applied)?;
                            Ok(applied)
                        })
                    };
                    let _ = reply.send(res);
                }
                HostCommand::SetDrs {
                    auto_enabled,
                    manual_scale_mille,
                    reply,
                } => {
                    let res = (|| -> Result<ServerFrameFeedbackMsg, String> {
                        if let Some(scale_raw) = manual_scale_mille {
                            let (scale, rec) = drs.set_manual_scale(scale_raw)?;
                            Ok(drs.apply_scale(
                                scale,
                                rec,
                                &mut session,
                                &controller,
                                conn.as_ref(),
                                dropped_late_frames,
                            ))
                        } else if let Some(enabled) = auto_enabled {
                            let (scale, rec) = drs.set_auto_enabled(enabled)?;
                            Ok(drs.apply_scale(
                                scale,
                                rec,
                                &mut session,
                                &controller,
                                conn.as_ref(),
                                dropped_late_frames,
                            ))
                        } else {
                            Ok(controller.current_feedback(0, dropped_late_frames))
                        }
                    })();
                    let _ = reply.send(res);
                }
                HostCommand::SetDrsBounds {
                    min_scale_mille,
                    max_scale_mille,
                    reply,
                } => {
                    let res = drs.set_bounds(min_scale_mille, max_scale_mille).map(|()| {
                        let scale = drs.controller.current_scale();
                        let rec = drs.controller.sampling_recommendation();
                        drs.apply_scale(
                            scale,
                            rec,
                            &mut session,
                            &controller,
                            conn.as_ref(),
                            dropped_late_frames,
                        )
                    });
                    let _ = reply.send(res);
                }
                HostCommand::SetResample { quality, reply } => {
                    drs.quality = quality;
                    let scale = drs.controller.current_scale();
                    let rec = drs.controller.sampling_recommendation();
                    let fb = drs.apply_scale(
                        scale,
                        rec,
                        &mut session,
                        &controller,
                        conn.as_ref(),
                        dropped_late_frames,
                    );
                    let _ = reply.send(Ok(fb));
                }
                HostCommand::SswRecord { action, reply } => {
                    let refresh_hz = controller.active_config().refresh_millihz.div_ceil(1_000);
                    let _ = reply.send(handle_ssw_record(&mut ssw_recorder, action, refresh_hz));
                }
            }
        }

        if matches!(mode, HostMode::Desktop { .. }) {
            // DRS commands above may have set CAS; the desktop stays 1:1.
            session.set_sampling(SamplingFilter::Bypass, drs.quality, 0);
        }

        // Synchronize encoder codec & negotiated headset refresh rate (`FX-4`)
        // before evaluating Desktop mode so desktop streams inherit the clamped rate.
        let desired_cfg = controller.active_config();
        if let Ok(target_codec) = vaapi_codec_for(desired_cfg.codec) {
            let codec_changed = target_codec != session.codec();
            let refresh_changed = desired_cfg.refresh_millihz != synced_refresh_millihz;
            if codec_changed || refresh_changed {
                let sbs_w = desired_cfg.eye_width.saturating_mul(2);
                let fps = desired_cfg.fps_num();
                if let Err(err) = session.reconfigure_with_codec(
                    target_codec,
                    sbs_w,
                    desired_cfg.eye_height,
                    fps,
                    desired_cfg.bitrate_bps,
                ) {
                    eprintln!("snail-server: encoder codec/refresh sync failed: {err}");
                } else {
                    synced_refresh_millihz = desired_cfg.refresh_millihz;
                    if let HostMode::Desktop {
                        source_id, stream, ..
                    } = mode
                    {
                        mode = HostMode::Desktop {
                            source_id,
                            stream,
                            refresh_millihz: desired_cfg.refresh_millihz,
                        };
                    } else {
                        let _ = drs.rebase(
                            desired_cfg.eye_width,
                            desired_cfg.eye_height,
                            desired_cfg.refresh_millihz,
                            false,
                            &controller,
                        );
                    }
                    if let Some(active_conn) = conn.as_ref() {
                        let fb = controller.current_feedback(0, dropped_late_frames);
                        let _ = send_feedback_with_retry(active_conn, fb);
                    }
                    last_published_frame = None;
                    mailbox.request_idr();
                    eprintln!(
                        "snail-server: encoder synced to {:?} {}x{}@{}fps ({} mHz, profile={})",
                        session.codec(),
                        sbs_w,
                        desired_cfg.eye_height,
                        fps,
                        desired_cfg.refresh_millihz,
                        session.profile_name(),
                    );
                }
            }
        }

        // Desktop mode: while no VR application is connected and the
        // headset understands desktop content, stream the captured monitor.
        // While a VR application IS connected and the headset opened the
        // in-VR desktop overlay (`DESKTOP_OVERLAY_V1`), keep capturing the
        // monitor and composite it as a 3D quad over the stereo VR scene.
        let mut active_vr_desktop_quad: Option<OverlayRenderQuad> = None;
        if let (Some(capture), Some(desktop_config)) = (desktop.as_mut(), config.desktop.as_ref()) {
            let want_desktop = conn.is_none() && desktop_config.link.session_desktop();
            let want_vr_overlay = conn.is_some() && desktop_config.link.overlay_visible();
            let want_layer = want_vr_overlay
                && matches!(mode, HostMode::Immersive)
                && desktop_config.link.layer_wanted();
            let want_capture = want_desktop || want_vr_overlay;
            let refresh = desktop_refresh(
                controller.effective_refresh_millihz(immersive.refresh_millihz),
                Some(&*capture),
            );
            let base_max_fps = u16::try_from(refresh / 1_000).unwrap_or(u16::MAX).max(1);
            // The layer shares the GPU with the VR application: half the
            // headset rate is plenty for a desktop (also used for encoder RC).
            let layer_fps = (base_max_fps / 2).max(LAYER_MIN_FPS);
            let max_fps = if want_layer || layer.is_some() {
                layer_fps
            } else {
                base_max_fps
            };
            capture.poll(
                &gpu,
                &mut CaptureTargets {
                    main: &mut session,
                    layer: layer.as_mut().map(LayerEncoder::session_mut),
                },
                want_capture.then_some(max_fps),
            );
            // Open, resize or close the layer encoder to match what the
            // headset shows and the desktop settings.
            let current_layer_gen = desktop_config.link.layer_session_generation();
            let active_codec = controller.active_config().codec;
            let layer_target =
                want_layer
                    .then(|| capture.selected_output())
                    .flatten()
                    .map(|output| {
                        let video = desktop_config.link.video_settings();
                        let size =
                            layer_stream_size(output.width, output.height, video.target_height);
                        (output.crtc_id, size, video.bitrate_kbps)
                    });
            match (layer.as_mut(), layer_target) {
                (Some(encoder), Some((source_id, (width, height), bitrate_kbps)))
                    if layer_session_gen == current_layer_gen
                        && desktop_config.link.layer() == Some(encoder.config())
                        && encoder.config().source_id == source_id
                        && encoder.config().codec == active_codec
                        && u32::from(encoder.config().width) == width
                        && u32::from(encoder.config().height) == height =>
                {
                    if encoder.bitrate_kbps() != bitrate_kbps {
                        match encoder.set_bitrate_kbps(bitrate_kbps) {
                            Ok(()) => eprintln!(
                                "snail-server: desktop layer bitrate {} Mbps",
                                bitrate_kbps / 1_000
                            ),
                            Err(error) => {
                                eprintln!("snail-server: desktop layer bitrate failed: {error}")
                            }
                        }
                    }
                }
                (_, Some((source_id, (width, height), bitrate_kbps)))
                    if layer_retry_after.is_none_or(|at| Instant::now() >= at) =>
                {
                    layer = None;
                    let opened = controller.allocate_stream_id().and_then(|stream_id| {
                        layer_revision = layer_revision.wrapping_add(1).max(1);
                        let layer_config = snail_protocol::DesktopLayerConfig {
                            stream_id,
                            config_revision: layer_revision,
                            initial_frame_id: FrameId::new(1),
                            codec: active_codec,
                            width: u16::try_from(width).map_err(|e| e.to_string())?,
                            height: u16::try_from(height).map_err(|e| e.to_string())?,
                            source_id,
                        };
                        LayerEncoder::open(
                            &gpu,
                            &config.render_node,
                            layer_config,
                            u32::from(layer_fps),
                            bitrate_kbps,
                        )
                    });
                    match opened {
                        Ok(mut encoder) => {
                            eprintln!(
                                "snail-server: desktop layer stream {} started: {width}x{height}@{layer_fps}fps {:?} {} Mbps",
                                encoder.config().stream_id.get(),
                                encoder.config().codec,
                                bitrate_kbps / 1_000
                            );
                            // The helper registers every buffer again, now
                            // into both encoders.
                            capture.restart(&mut CaptureTargets {
                                main: &mut session,
                                layer: Some(encoder.session_mut()),
                            });
                            last_desktop = None;
                            layer_dirty = false;
                            layer_idr = true;
                            layer_encode_errors = 0;
                            layer_session_gen = current_layer_gen;
                            desktop_config.link.set_layer(Some(encoder.config()));
                            layer = Some(encoder);
                            layer_retry_after = None;
                        }
                        Err(error) => {
                            eprintln!(
                                "snail-server: desktop layer unavailable, compositing into the eyes: {error}"
                            );
                            desktop_config.link.set_layer(None);
                            layer_retry_after = Some(Instant::now() + LAYER_RETRY_INTERVAL);
                            comp_state.dirty = true;
                        }
                    }
                }
                (Some(_), None) => {
                    layer = None;
                    layer_dirty = false;
                    layer_idr = false;
                    layer_encode_errors = 0;
                    desktop_config.link.set_layer(None);
                    eprintln!("snail-server: desktop layer stream stopped");
                }
                _ => {}
            }
            if !want_capture {
                last_desktop = None;
                desktop_dirty = false;
            }
            let desired_desktop_bitrate_bps = desktop_config
                .link
                .video_settings()
                .bitrate_kbps
                .saturating_mul(1_000);
            let target = if want_desktop {
                capture.selected_output().map(|output| {
                    let video = desktop_config.link.video_settings();
                    HostMode::Desktop {
                        source_id: output.crtc_id,
                        stream: layer_stream_size(output.width, output.height, video.target_height),
                        refresh_millihz: refresh,
                    }
                })
            } else {
                None
            };
            let next = target.unwrap_or(HostMode::Immersive);
            if next != mode {
                let (eye_width, eye_height, refresh_millihz, bitrate_bps, content) = match next {
                    HostMode::Desktop {
                        source_id,
                        stream,
                        refresh_millihz,
                    } => (
                        stream.0 / 2,
                        stream.1,
                        refresh_millihz,
                        desired_desktop_bitrate_bps,
                        StreamContent::Desktop { source_id },
                    ),
                    HostMode::Immersive => (
                        immersive.eye_width,
                        immersive.eye_height,
                        immersive.refresh_millihz,
                        immersive.bitrate_bps,
                        StreamContent::Immersive,
                    ),
                };
                let effective_refresh = controller.effective_refresh_millihz(refresh_millihz);
                match apply_reconfigure(
                    &mut session,
                    &controller,
                    eye_width,
                    eye_height,
                    refresh_millihz,
                    bitrate_bps,
                    FrameId::new(next_frame_num),
                    config.standalone_preconfirmed,
                    content,
                ) {
                    Ok(_) => {
                        eprintln!(
                            "snail-server: stream switched to {} ({}x{} @ {} mHz)",
                            match next {
                                HostMode::Desktop { .. } => "desktop",
                                HostMode::Immersive => "immersive",
                            },
                            eye_width * 2,
                            eye_height,
                            effective_refresh
                        );
                        mode = next;
                        if matches!(mode, HostMode::Desktop { .. }) {
                            desktop_bitrate_bps = bitrate_bps;
                        }
                        synced_refresh_millihz = effective_refresh;
                        capture.note_mode(matches!(mode, HostMode::Desktop { .. }));
                        last_published_frame = None;
                        mailbox.request_idr();
                        if !want_capture {
                            last_desktop = None;
                        }
                        desktop_dirty =
                            matches!(mode, HostMode::Desktop { .. }) && last_desktop.is_some();
                        if matches!(mode, HostMode::Desktop { .. }) {
                            session.set_sampling(SamplingFilter::Bypass, drs.quality, 0);
                        } else {
                            let _ = drs.rebase(
                                eye_width,
                                eye_height,
                                effective_refresh,
                                false,
                                &controller,
                            );
                            let scale = drs.controller.current_scale();
                            let rec = drs.controller.sampling_recommendation();
                            drs.apply_scale(
                                scale,
                                rec,
                                &mut session,
                                &controller,
                                None,
                                dropped_late_frames,
                            );
                        }
                        if let Ok(mut guard) = report.lock() {
                            guard.desktop_switches = guard.desktop_switches.saturating_add(1);
                        }
                    }
                    Err(error) => {
                        eprintln!("snail-server: desktop stream switch failed: {error}");
                    }
                }
            } else if matches!(mode, HostMode::Desktop { .. })
                && desired_desktop_bitrate_bps != desktop_bitrate_bps
            {
                match session
                    .set_bitrate_bps(desired_desktop_bitrate_bps)
                    .and_then(|()| {
                        let applied = session.bitrate_bps();
                        controller.set_bitrate_bps(applied)?;
                        Ok(applied)
                    }) {
                    Ok(applied) => {
                        desktop_bitrate_bps = applied;
                        eprintln!(
                            "snail-server: desktop stream bitrate {} Mbps",
                            applied / 1_000_000
                        );
                    }
                    Err(error) => {
                        eprintln!("snail-server: desktop stream bitrate failed: {error}");
                    }
                }
            }
            if want_vr_overlay && matches!(mode, HostMode::Immersive) {
                if let Some(frame) = capture.take_frame() {
                    last_desktop = Some(frame);
                    if layer.is_some() {
                        layer_dirty = true;
                    } else {
                        comp_state.dirty = true;
                    }
                }
                if let Some(encoder) = layer.as_mut() {
                    // The headset shows the desktop on its own layer: encode
                    // only new desktop frames (or an IDR it asked for).
                    let link = &desktop_config.link;
                    if link.layer_frames().take_idr_request() {
                        layer_idr = true;
                    }
                    let pose = latest_pose_in_history(&pose_history);
                    if let (true, Some(frame), Some(pose)) =
                        (layer_dirty || layer_idr, last_desktop, pose)
                    {
                        match encoder.encode(&frame, &pose, layer_idr) {
                            Ok(layer_frame) => {
                                link.layer_frames().publish(layer_frame);
                                layer_dirty = false;
                                layer_idr = false;
                                layer_encode_errors = 0;
                                if let Ok(mut guard) = report.lock() {
                                    guard.layer_frames = guard.layer_frames.saturating_add(1);
                                }
                            }
                            Err(error) => {
                                layer_encode_errors = layer_encode_errors.saturating_add(1);
                                layer_idr = true;
                                eprintln!(
                                    "snail-server: desktop layer encode failed ({layer_encode_errors}): {error}"
                                );
                                if layer_encode_errors >= LAYER_MAX_ENCODE_ERRORS {
                                    eprintln!(
                                        "snail-server: closing desktop layer after repeated encode errors; compositing into the eyes"
                                    );
                                    layer = None;
                                    layer_dirty = false;
                                    layer_idr = false;
                                    layer_encode_errors = 0;
                                    link.set_layer(None);
                                    layer_retry_after =
                                        Some(Instant::now() + LAYER_RETRY_INTERVAL);
                                    comp_state.dirty = true;
                                }
                            }
                        }
                    }
                } else {
                    let overlay = desktop_config.link.overlay();
                    if overlay.visible {
                        if let Some(frame) = last_desktop {
                            active_vr_desktop_quad =
                                Some(resolve_desktop_overlay_quad(&overlay, &frame));
                        }
                    }
                }
            }
            if matches!(mode, HostMode::Desktop { .. }) {
                if let Some(frame) = capture.take_frame() {
                    last_desktop = Some(frame);
                    desktop_dirty = true;
                }
                // A still desktop sends nothing, but a lost or new stream
                // needs a keyframe of what is on screen now.
                if last_published_frame.is_none() || mailbox.take_idr_request() {
                    if last_published_frame.is_some() {
                        mailbox.request_idr();
                    }
                    desktop_dirty |= last_desktop.is_some();
                }
                if let (true, Some(frame)) = (desktop_dirty, last_desktop) {
                    let latest_seq = latest_pose_in_history(&pose_history).map(|p| p.sequence);
                    let backoff_active = last_desktop_fail_at
                        .is_some_and(|at| at.elapsed() < Duration::from_millis(25))
                        && last_desktop_fail_pose_seq == latest_seq;
                    if !backoff_active {
                        let encoded = encode_desktop_frame(
                            &frame,
                            &mut session,
                            &controller,
                            &mailbox,
                            &pose_history,
                            &controllers_latest,
                            &mut next_frame_num,
                            &mut last_confirmed_rev,
                            &mut last_published_frame,
                            &mut dropped_late_frames,
                            config.min_send_lead_ms,
                            &report,
                            &latency,
                        );
                        if encoded {
                            desktop_dirty = false;
                            last_desktop_fail_pose_seq = None;
                            last_desktop_fail_at = None;
                        } else {
                            last_desktop_fail_pose_seq = latest_seq;
                            last_desktop_fail_at = Some(Instant::now());
                        }
                    }
                }
            }
        }

        // 3. Accept incoming Canal B client when disconnected.
        if conn.is_none() {
            match listener.accept() {
                Ok(c) => {
                    let _ = c.set_nonblocking(true);
                    drs.on_client_connected(&controller);
                    drs.set_ssw_mode(
                        mailbox.ssw_mode().index(),
                        mailbox.ssw_active(),
                        &controller,
                    );
                    let fb = controller.current_feedback(0, dropped_late_frames);
                    let _ = send_feedback_with_retry(&c, fb);
                    conn = Some(c);
                    last_published_frame = None;
                    mailbox.request_idr();
                    last_submit_at = None;
                    if let Ok(mut guard) = report.lock() {
                        guard.connections = guard.connections.saturating_add(1);
                    }
                    if matches!(mode, HostMode::Desktop { .. }) {
                        // Switch to the immersive stream (top of the loop)
                        // before reading any eye into the desktop stream.
                        continue;
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }

        let Some(active_conn) = conn.as_ref() else {
            if let Some(spectator) = spectator.as_mut() {
                spectator.poll_idle();
            }
            thread::sleep(Duration::from_millis(1));
            continue;
        };

        if drs.set_ssw_mode(
            mailbox.ssw_mode().index(),
            mailbox.ssw_active(),
            &controller,
        ) {
            let fb = controller.current_feedback(0, dropped_late_frames);
            let _ = send_feedback_with_retry(active_conn, fb);
        }

        // 4. Drain all queued Canal B messages (`FX-3`), applying every non-eye
        // registration/overlay update in order while composing & encoding ONLY
        // the latest complete `(L, R)` eye pair.
        let batch = drain_frame_ipc_messages(
            active_conn,
            &mut pending_left,
            &mut pending_right,
            |control_msg| match control_msg {
                FrameClientMessage::RegisterImage { msg, dmabuf_fd } => {
                    if let Some(spectator) = spectator.as_mut() {
                        if let Ok(dup) = dmabuf_fd.try_clone() {
                            spectator.on_register(&msg, dup);
                        } else {
                            spectator.on_unregister(msg.image_id);
                        }
                    }
                    if session.register_image(&msg, dmabuf_fd).is_ok() {
                        if let Ok(mut guard) = report.lock() {
                            guard.registered_images = guard.registered_images.saturating_add(1);
                        }
                    }
                }
                FrameClientMessage::UnregisterImage(msg) => {
                    if let Some(spectator) = spectator.as_mut() {
                        spectator.on_unregister(msg.image_id);
                    }
                    if session.unregister_image(msg.image_id).unwrap_or(false) {
                        if let Ok(mut guard) = report.lock() {
                            guard.unregistered_images = guard.unregistered_images.saturating_add(1);
                        }
                    }
                }
                FrameClientMessage::UploadRawImage { msg, rgba_fd } => {
                    if let Ok(bytes) = read_raw_rgba_fd(rgba_fd, msg.mem_size) {
                        if session
                            .upload_raw_rgba(msg.image_id, msg.width, msg.height, &bytes)
                            .is_ok()
                        {
                            comp_state.dirty = true;
                            if let Ok(mut guard) = report.lock() {
                                guard.registered_images = guard.registered_images.saturating_add(1);
                            }
                        }
                    }
                }
                FrameClientMessage::OverlayLayer(msg) => {
                    let idx = usize::from(msg.slot);
                    if idx < comp_state.overlays.len() {
                        comp_state.overlays[idx] = msg.visible.then_some(msg);
                        comp_state.dirty = true;
                    }
                }
                FrameClientMessage::CompositorVisuals(msg) => {
                    comp_state.visuals = msg;
                    comp_state.dirty = true;
                }
                FrameClientMessage::SubmitEye { .. } => {}
            },
        );
        let mut progressed = batch.progressed;
        if batch.submitted_eyes > 0 || batch.stale_pairs_dropped > 0 {
            if let Ok(mut guard) = report.lock() {
                guard.submitted_eyes = guard.submitted_eyes.saturating_add(batch.submitted_eyes);
                guard.stale_eye_pairs_dropped = guard
                    .stale_eye_pairs_dropped
                    .saturating_add(batch.stale_pairs_dropped);
            }
        }
        if !batch.disconnected {
            for released_id in batch.released_stale_image_ids {
                let fb = controller.current_feedback(released_id, dropped_late_frames);
                let _ = send_feedback_with_retry(active_conn, fb);
            }
        }
        if batch.disconnected {
            conn = None;
            comp_state = HostCompositorState::default();
            if let Some(spectator) = spectator.as_mut() {
                spectator.on_disconnect();
            }
        } else if let Some(((l_msg, l_fd), (r_msg, r_fd))) = batch.latest_pair {
            comp_state.last_eyes = Some((l_msg, r_msg));
            comp_state.last_eye_at = Some(Instant::now());
            comp_state.dirty = false;
            let source_time = SystemMonotonicClock
                .now()
                .unwrap_or_else(|_| TimestampNs::new(snail_core::ClockDomain::Pc, 1));
            let inter_frame_gap_ns = last_submit_at
                .replace(Instant::now())
                .map(|prev| u64::try_from(prev.elapsed().as_nanos()).unwrap_or(u64::MAX));
            let (lookup_res, used_fallback) =
                lookup_render_pose(&pose_history, l_msg.pose_sequence, |seq| {
                    pose_slot.head_pose_by_sequence(seq)
                });
            if used_fallback {
                if let Ok(mut guard) = report.lock() {
                    guard.pose_history_fallbacks = guard.pose_history_fallbacks.saturating_add(1);
                }
            }
            if let Some(prepared) = prepare_encode_frame(
                lookup_res,
                &controllers_latest,
                &controller,
                &mailbox,
                source_time,
                config.min_send_lead_ms,
                &report,
            ) {
                if last_confirmed_rev != Some(prepared.confirmed_rev) {
                    last_confirmed_rev = Some(prepared.confirmed_rev);
                    last_published_frame = None;
                    mailbox.request_idr();
                }
                let fid = FrameId::new(next_frame_num);
                next_frame_num = next_frame_num.saturating_add(1);
                let force_idr = last_published_frame.is_none() || mailbox.take_idr_request();
                let mut params = comp_state.build_render_params(
                    &prepared.pose.head.pose,
                    &controllers_latest,
                    !comp_state.visuals.rendering_suspended,
                );
                if let Some(quad) = active_vr_desktop_quad {
                    append_desktop_overlay(&mut params, quad);
                }
                let encode_started = Instant::now();
                if !mailbox.ssw_active() {
                    ssw.chain.clear();
                }
                let ssw_frame = mailbox.ssw_active().then(|| ssw_frame_of(&prepared, fid));
                let mut ssw_submitted = None;
                match session.compose_and_encode_composited_gop_with(
                    Some(&l_msg),
                    Some(&r_msg),
                    l_fd,
                    r_fd,
                    fid,
                    source_time,
                    &params,
                    true,
                    force_idr,
                    // The estimator works on the GPU while the
                    // media engine encodes this frame.
                    |luma| {
                        if let Some(frame) = ssw_frame {
                            ssw_submitted = ssw.submit(&gpu, luma, frame);
                        }
                    },
                ) {
                    Ok((au, timings)) => {
                        let elapsed_u64 =
                            u64::try_from(encode_started.elapsed().as_nanos()).unwrap_or(u64::MAX);
                        observe_encode_timings(
                            &latency,
                            timings,
                            elapsed_u64,
                            Some((&l_msg, &r_msg)),
                            source_time,
                        );
                        let timing_fb = RenderTimingFeedback {
                            gpu_render_ns: (r_msg.render_work_ns > 0)
                                .then_some(r_msg.render_work_ns),
                            cpu_submit_ns: None,
                            encode_ns: elapsed_u64,
                            deadline_missed: r_msg.deadline_missed,
                        };
                        drs.set_ssw_mode(
                            mailbox.ssw_mode().index(),
                            mailbox.ssw_active(),
                            &controller,
                        );
                        drs.observe_frame(
                            timing_fb,
                            inter_frame_gap_ns,
                            &mut session,
                            &controller,
                            Some(active_conn),
                            dropped_late_frames,
                        );
                        if let Ok(mut guard) = report.lock() {
                            guard.encoded_frames = guard.encoded_frames.saturating_add(1);
                            guard.drs = Some(drs.telemetry.snapshot());
                            guard.sampling = session.sampling_stats();
                        }
                        let publish_codec = session_video_codec(&session);
                        let publish_now = SystemMonotonicClock.now().unwrap_or(source_time);
                        let published = finish_publish_prepared(
                            &prepared,
                            publish_codec,
                            &au,
                            &mut last_published_frame,
                            &mailbox,
                            publish_now,
                            config.min_send_lead_ms,
                            &report,
                        );
                        if !published {
                            dropped_late_frames = dropped_late_frames.saturating_add(1);
                        }
                        // Streamers: the stable view of this frame, before the
                        // game is told it may reuse the eye images.
                        if let Some(spectator) = spectator.as_mut() {
                            spectator.on_frame(
                                &l_msg,
                                prepared.pose.head.pose.orientation,
                                source_time.as_nanos(),
                            );
                        }
                        let fb = controller.current_feedback(r_msg.image_id, dropped_late_frames);
                        let _ = send_feedback_with_retry(active_conn, fb);
                        if let Some(estimating) = ssw_submitted {
                            let field = if estimating {
                                let keyframe =
                                    matches!(au.dependency, AccessUnitDependency::Independent);
                                ssw.collect(
                                    keyframe,
                                    mailbox.ssw_budget_kbps(),
                                    prepared.spatial_revision,
                                )
                            } else {
                                ssw.wait_priming();
                                None
                            };
                            if published {
                                if let Some(field) = field {
                                    mailbox.try_publish_motion(field);
                                }
                            } else {
                                // The headset will not have this
                                // frame (including a priming frame):
                                // never use it as `prev`.
                                ssw.chain.clear();
                            }
                            if let Ok(mut guard) = report.lock() {
                                guard.ssw = ssw.stats;
                            }
                        }
                        // After the frame is on its way: the readback
                        // only delays the next one.
                        if let Some(recorder) = ssw_recorder.as_mut() {
                            record_ssw_frame(recorder, &mut session, &prepared, fid);
                        }
                    }
                    Err(_) => {
                        if ssw_submitted.is_some() {
                            ssw.discard_and_clear();
                        }
                        mailbox.request_idr();
                        if let Ok(mut guard) = report.lock() {
                            guard.encode_errors = guard.encode_errors.saturating_add(1);
                            guard.ssw = ssw.stats;
                        }
                    }
                }
            } else {
                dropped_late_frames = dropped_late_frames.saturating_add(1);
                let fb = controller.current_feedback(r_msg.image_id, dropped_late_frames);
                let _ = send_feedback_with_retry(active_conn, fb);
            }
        }

        // 5. While scene Submit() stalls (e.g., world load/fade/overlay), keep Quest rendered cleanly.
        let active_cfg = controller.active_config();
        let idle_period = Duration::from_nanos(
            (1_000_000_000_000_u64 / u64::from(active_cfg.refresh_millihz.max(30_000)))
                .max(16_000_000),
        );
        let eye_stalled = pending_left.is_none()
            && pending_right.is_none()
            && comp_state
                .last_eye_at
                .is_none_or(|t| t.elapsed() >= Duration::from_millis(60));
        let ready_for_idle = comp_state.dirty
            || comp_state
                .last_idle_encode_at
                .is_none_or(|t| t.elapsed() >= idle_period);
        if (comp_state.has_active_layers() || active_vr_desktop_quad.is_some())
            && eye_stalled
            && ready_for_idle
        {
            if let Some(latest_pose) = latest_pose_in_history(&pose_history) {
                if controller
                    .confirmed_stream()
                    .is_some_and(|(_, rev)| rev == active_cfg.config_revision)
                {
                    let reuse_eyes = !comp_state.visuals.rendering_suspended
                        && comp_state.visuals.scene_fade_rgba[3] < 0.99
                        && comp_state
                            .last_eye_at
                            .is_some_and(|t| t.elapsed() < Duration::from_millis(200))
                        && comp_state.last_eyes.is_some_and(|(l, r)| {
                            session.has_image(l.image_id) && session.has_image(r.image_id)
                        });
                    let (opt_l, opt_r, pose_for_meta) = if reuse_eyes {
                        let (l, r) = comp_state.last_eyes.unwrap();
                        let (matched, used_fallback) =
                            lookup_render_pose(&pose_history, l.pose_sequence, |seq| {
                                pose_slot.head_pose_by_sequence(seq)
                            });
                        if used_fallback {
                            if let Ok(mut guard) = report.lock() {
                                guard.pose_history_fallbacks =
                                    guard.pose_history_fallbacks.saturating_add(1);
                            }
                        }
                        (Some(l), Some(r), matched.unwrap_or(latest_pose))
                    } else {
                        (None, None, latest_pose)
                    };
                    let mut params = comp_state.build_render_params(
                        &pose_for_meta.head.pose,
                        &controllers_latest,
                        opt_l.is_some() && opt_r.is_some(),
                    );
                    if let Some(quad) = active_vr_desktop_quad {
                        append_desktop_overlay(&mut params, quad);
                    }
                    let source_time = SystemMonotonicClock
                        .now()
                        .unwrap_or_else(|_| TimestampNs::new(snail_core::ClockDomain::Pc, 1));
                    comp_state.last_idle_encode_at = Some(Instant::now());
                    comp_state.dirty = false;
                    if let Some(prepared) = prepare_encode_frame(
                        Some(pose_for_meta),
                        &controllers_latest,
                        &controller,
                        &mailbox,
                        source_time,
                        config.min_send_lead_ms,
                        &report,
                    ) {
                        if last_confirmed_rev != Some(prepared.confirmed_rev) {
                            last_confirmed_rev = Some(prepared.confirmed_rev);
                            last_published_frame = None;
                            mailbox.request_idr();
                        }
                        let fid = FrameId::new(next_frame_num);
                        next_frame_num = next_frame_num.saturating_add(1);
                        let force_idr =
                            last_published_frame.is_none() || mailbox.take_idr_request();
                        let idle_encode_started = Instant::now();
                        match session.compose_and_encode_composited_gop(
                            opt_l.as_ref(),
                            opt_r.as_ref(),
                            None,
                            None,
                            fid,
                            source_time,
                            &params,
                            true,
                            force_idr,
                        ) {
                            Ok((au, timings)) => {
                                let idle_encode_u64 =
                                    u64::try_from(idle_encode_started.elapsed().as_nanos())
                                        .unwrap_or(u64::MAX);
                                observe_encode_timings(
                                    &latency,
                                    timings,
                                    idle_encode_u64,
                                    None,
                                    source_time,
                                );
                                if let Ok(mut guard) = report.lock() {
                                    guard.encoded_frames = guard.encoded_frames.saturating_add(1);
                                    guard.sampling = session.sampling_stats();
                                }
                                let publish_codec = session_video_codec(&session);
                                let publish_now = SystemMonotonicClock.now().unwrap_or(source_time);
                                let published = finish_publish_prepared(
                                    &prepared,
                                    publish_codec,
                                    &au,
                                    &mut last_published_frame,
                                    &mailbox,
                                    publish_now,
                                    config.min_send_lead_ms,
                                    &report,
                                );
                                if !published {
                                    dropped_late_frames = dropped_late_frames.saturating_add(1);
                                } else {
                                    // An idle frame replaces the last frame on the headset.
                                    ssw.chain.clear();
                                }
                            }
                            Err(_) => {
                                mailbox.request_idr();
                                if let Ok(mut guard) = report.lock() {
                                    guard.encode_errors = guard.encode_errors.saturating_add(1);
                                }
                            }
                        }
                    } else {
                        dropped_late_frames = dropped_late_frames.saturating_add(1);
                    }
                    progressed = true;
                }
            }
        }

        if !progressed {
            if let Some(ref c) = conn {
                let _ = c.poll_readable(1);
            }
        }
    }
}

/// SSW motion estimation on the frame thread (plan PR-6): the GPU
/// estimator, built for the current stream size, and the frame chain.
#[derive(Default)]
struct HostSsw {
    estimator: Option<GpuMotionEstimator>,
    /// SBS stream extent the estimator was built for.
    extent: (u32, u32),
    chain: SswChain,
    stats: SswSendStats,
    /// Stream extent at which the estimator failed; it is not retried for
    /// that size (a resize tries again).
    failed_at: Option<(u32, u32)>,
}

impl HostSsw {
    /// Submits frame N between composition and encoding. Returns `None` if
    /// skipped/failed, `Some(false)` when priming, `Some(true)` when an
    /// estimate is coming.
    fn submit(
        &mut self,
        gpu: &GpuDevice,
        luma: &ImportedDmaBufImage,
        frame: SswFrame,
    ) -> Option<bool> {
        let extent = (luma.width, luma.height);
        if self.failed_at == Some(extent) {
            return None;
        }
        if self.estimator.is_none() || self.extent != extent {
            self.chain.clear();
            self.estimator = None;
            let (eye_w, eye_h) = ((luma.width / 4) as usize, (luma.height / 2) as usize);
            // The FOV the compositor uses for the stream (vrclient defaults).
            let fov = CompositorRenderParams::default();
            let eye = |t: [f32; 4]| EyeIntrinsics {
                tan_left: t[0],
                tan_right: t[1],
                tan_up: t[2],
                tan_down: t[3],
                width: eye_w,
                height: eye_h,
            };
            let config = EstimatorConfig {
                scan: Scan::Parallel,
                ..EstimatorConfig::default()
            };
            match GpuMotionEstimator::new(
                gpu,
                &[eye(fov.left_fov_tan), eye(fov.right_fov_tan)],
                config,
            ) {
                Ok(estimator) => {
                    self.estimator = Some(estimator);
                    self.extent = extent;
                }
                Err(error) => {
                    self.fail(extent, &error.to_string());
                    return None;
                }
            }
        }
        let reset = self.chain.begin(frame);
        let estimator = self.estimator.as_mut()?;
        if reset {
            estimator.reset();
            self.stats.resets += 1;
        }
        match estimator.submit_sbs_luma(luma, frame.orientation, self.chain.temporal()) {
            Ok(estimating) => Some(estimating),
            Err(error) => {
                self.fail(extent, &error.to_string());
                None
            }
        }
    }

    /// Waits for a priming-only GPU submission so the NV12 luma plane is no
    /// longer read before any subsequent reuse or reconfigure.
    fn wait_priming(&mut self) {
        if let Some(estimator) = self.estimator.as_mut() {
            if let Err(error) = estimator.collect() {
                self.fail(self.extent, &error.to_string());
            }
        }
    }

    /// Waits for any pending GPU submission and breaks the frame chain after
    /// an encode failure.
    fn discard_and_clear(&mut self) {
        self.wait_priming();
        self.chain.clear();
    }

    /// Collects the estimate of the frame submitted last and builds its field.
    fn collect(
        &mut self,
        keyframe: bool,
        budget_kbps: u32,
        spatial_revision: u64,
    ) -> Option<LiveMotionField> {
        let estimator = self.estimator.as_mut()?;
        match estimator.collect() {
            Ok(Some((estimate, timing))) => {
                self.stats.record_timing(timing.gpu_ns, timing.wall_ns);
                let result =
                    self.chain
                        .complete(&estimate, keyframe, budget_kbps, spatial_revision);
                self.stats.record(&result, estimate.scene_cut);
                result.ok()
            }
            Ok(None) => None,
            Err(error) => {
                self.fail(self.extent, &error.to_string());
                None
            }
        }
    }

    fn fail(&mut self, extent: (u32, u32), error: &str) {
        self.stats.errors += 1;
        self.estimator = None;
        self.chain.clear();
        self.failed_at = Some(extent);
        eprintln!(
            "SSW: motion estimation off for {}x{} after a GPU error: {error}",
            extent.0, extent.1
        );
    }
}

/// The estimator's view of a frame about to be encoded.
fn ssw_frame_of(prepared: &PreparedFrame, frame_id: FrameId) -> SswFrame {
    SswFrame {
        frame_id,
        render_ns: prepared.pose.pose_time_headset.as_nanos(),
        config_revision: prepared.confirmed_rev,
        reference_space_generation: prepared.pose.reference_space_generation.get(),
        keyframe: false,
        orientation: Quat(prepared.pose.head.pose.orientation),
    }
}

fn handle_ssw_record(
    recorder: &mut Option<SswRecorder>,
    action: SswRecordAction,
    refresh_hz: u32,
) -> Result<String, String> {
    match action {
        SswRecordAction::Start(request) => {
            if recorder.as_ref().is_some_and(|r| !r.is_closed()) {
                return Err(
                    "an SSW recording is already running ('ssw-record stop' ends it)".into(),
                );
            }
            // Joins the previous writer, which has nothing left to write.
            *recorder = None;
            let fov = CompositorRenderParams::default();
            let new =
                SswRecorder::start(&request, refresh_hz, [fov.left_fov_tan, fov.right_fov_tan])?;
            let status = new.status();
            *recorder = Some(new);
            Ok(format!(
                "SSW-RECORD armed: {} frames ({} s at {refresh_hz} Hz) to {}, starting {} s after the first game frame",
                status.target_frames,
                request.seconds,
                request.dir.display(),
                request.delay_seconds
            ))
        }
        SswRecordAction::Stop => match recorder {
            Some(r) if !r.is_closed() => {
                r.stop("stopped from the console".into());
                Ok(r.status().to_string())
            }
            _ => Err("no SSW recording is running".into()),
        },
        SswRecordAction::Status => Ok(recorder.as_ref().map_or_else(
            || "SSW-RECORD idle ('ssw-record <dir> [seconds] [delay]' starts one)".to_owned(),
            |r| r.status().to_string(),
        )),
    }
}

/// Reads back the luma of the frame just encoded and queues it, if the
/// recorder wants it.
fn record_ssw_frame(
    recorder: &mut SswRecorder,
    session: &mut ZeroCopyVideoSession,
    prepared: &PreparedFrame,
    frame_id: FrameId,
) {
    if !recorder.wants_frame(Instant::now()) {
        return;
    }
    let mut luma = Vec::new();
    match session.read_last_luma(&mut luma) {
        Ok((width, height)) => recorder.push(SswRecordFrame {
            frame_id: frame_id.get(),
            render_ns: prepared.pose.pose_time_headset.as_nanos(),
            config_revision: prepared.confirmed_rev,
            reference_space_generation: prepared.pose.reference_space_generation.get(),
            position: prepared.pose.head.pose.position,
            orientation: prepared.pose.head.pose.orientation,
            width,
            height,
            luma,
        }),
        Err(error) => {
            recorder.readback_failed(&error);
            eprintln!("{}", recorder.status());
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn apply_reconfigure(
    session: &mut ZeroCopyVideoSession,
    controller: &DynamicStreamController,
    eye_width: u32,
    eye_height: u32,
    refresh_millihz: u32,
    bitrate_bps: u32,
    initial_frame_id: FrameId,
    confirm_immediately: bool,
    content: StreamContent,
) -> Result<StreamStart, String> {
    let sbs_w = eye_width
        .checked_mul(2)
        .ok_or_else(|| "SBS width overflow".to_string())?;
    let effective_refresh = controller.effective_refresh_millihz(refresh_millihz);
    let fps = (effective_refresh / 1_000).max(30);
    let target_codec = vaapi_codec_for(controller.active_config().codec)?;
    session.reconfigure_with_codec(target_codec, sbs_w, eye_height, fps, bitrate_bps)?;
    eprintln!(
        "snail-server: encoder {:?} reconfigured {}x{}@{}fps bitrate={}Mbps (profile={})",
        session.codec(),
        sbs_w,
        eye_height,
        fps,
        bitrate_bps / 1_000_000,
        session.profile_name(),
    );
    let (_, start, _) = controller.request_reconfigure_with_content(
        eye_width,
        eye_height,
        refresh_millihz,
        bitrate_bps,
        initial_frame_id,
        confirm_immediately,
        content,
    )?;
    Ok(start)
}

/// Stream rate of desktop mode: the headset's rate, at most the monitor's.
fn desktop_refresh(immersive_millihz: u32, capture: Option<&DesktopCapture>) -> u32 {
    let monitor = capture
        .and_then(DesktopCapture::selected_output)
        .map_or(0, |output| output.refresh_millihz);
    if monitor >= 30_000 {
        immersive_millihz.min(monitor)
    } else {
        immersive_millihz
    }
}

/// Encodes and publishes one desktop frame. False when it must be retried
/// (stream not confirmed yet, no headset pose, encoder error).
#[allow(clippy::too_many_arguments)]
fn encode_desktop_frame(
    frame: &DesktopFrame,
    session: &mut ZeroCopyVideoSession,
    controller: &DynamicStreamController,
    mailbox: &LiveVideoMailbox,
    pose_history: &[Option<PoseUpdate>; POSE_HISTORY_LEN],
    controllers_latest: &[TouchPlusControllerState; 2],
    next_frame_num: &mut u64,
    last_confirmed_rev: &mut Option<u32>,
    last_published_frame: &mut Option<FrameId>,
    dropped_late_frames: &mut u64,
    min_send_lead_ms: u64,
    report: &Arc<Mutex<FrameHostReport>>,
    latency: &Arc<Mutex<E2eLatencyHooks>>,
) -> bool {
    let source_time = SystemMonotonicClock
        .now()
        .unwrap_or_else(|_| TimestampNs::new(snail_core::ClockDomain::Pc, 1));
    let Some(prepared) = prepare_encode_frame(
        latest_pose_in_history(pose_history),
        controllers_latest,
        controller,
        mailbox,
        source_time,
        min_send_lead_ms,
        report,
    ) else {
        return false;
    };
    if *last_confirmed_rev != Some(prepared.confirmed_rev) {
        *last_confirmed_rev = Some(prepared.confirmed_rev);
        *last_published_frame = None;
    }
    let fid = FrameId::new(*next_frame_num);
    *next_frame_num = next_frame_num.saturating_add(1);
    let force_idr = last_published_frame.is_none() || mailbox.take_idr_request();
    let params = CompositorRenderParams {
        desktop: Some(frame.compose),
        ..CompositorRenderParams::default()
    };
    let started = Instant::now();
    match session.compose_and_encode_composited_gop(
        None,
        None,
        None,
        None,
        fid,
        source_time,
        &params,
        true,
        force_idr,
    ) {
        Ok((au, timings)) => {
            let elapsed = u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX);
            observe_encode_timings(latency, timings, elapsed, None, source_time);
            if let Ok(mut guard) = report.lock() {
                guard.encoded_frames = guard.encoded_frames.saturating_add(1);
                guard.desktop_frames = guard.desktop_frames.saturating_add(1);
                guard.sampling = session.sampling_stats();
            }
            let now = SystemMonotonicClock.now().unwrap_or(source_time);
            if !finish_publish_prepared(
                &prepared,
                session_video_codec(session),
                &au,
                last_published_frame,
                mailbox,
                now,
                min_send_lead_ms,
                report,
            ) {
                *dropped_late_frames = dropped_late_frames.saturating_add(1);
            }
            true
        }
        Err(error) => {
            mailbox.request_idr();
            if let Ok(mut guard) = report.lock() {
                guard.encode_errors = guard.encode_errors.saturating_add(1);
            }
            eprintln!("snail-server: desktop encode failed: {error}");
            false
        }
    }
}

fn send_feedback_with_retry(conn: &FrameIpcServerConn, fb: ServerFrameFeedbackMsg) -> bool {
    let started = std::time::Instant::now();
    loop {
        match conn.send_feedback(fb, true) {
            Ok(()) => return true,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                if started.elapsed() >= FEEDBACK_FLUSH_TIMEOUT {
                    return false;
                }
                thread::sleep(Duration::from_millis(1));
            }
            Err(_) => return false,
        }
    }
}

#[allow(clippy::too_many_arguments)]
struct PreparedFrame {
    spatial_revision: u64,
    confirmed_rev: u32,
    pose: PoseUpdate,
    render_tracking: RuntimeTracking,
}

fn record_admission_drop(report: &Arc<Mutex<FrameHostReport>>, err: AdmissionError) {
    if let Ok(mut guard) = report.lock() {
        guard.dropped_admission = guard.dropped_admission.saturating_add(1);
        match err {
            AdmissionError::Invalid => {
                guard.dropped_admission_invalid = guard.dropped_admission_invalid.saturating_add(1);
            }
            AdmissionError::SourceChanged => {
                guard.dropped_admission_source_changed =
                    guard.dropped_admission_source_changed.saturating_add(1);
            }
            AdmissionError::Late => {
                guard.dropped_admission_late = guard.dropped_admission_late.saturating_add(1);
            }
        }
    }
}

/// Validates readiness, pose binding, and send budget before spending GPU/VA-API work.
#[allow(clippy::too_many_arguments)]
fn prepare_encode_frame(
    pose: Option<PoseUpdate>,
    controllers: &[TouchPlusControllerState; 2],
    controller: &DynamicStreamController,
    mailbox: &LiveVideoMailbox,
    source_time: TimestampNs,
    min_send_lead_ms: u64,
    report: &Arc<Mutex<FrameHostReport>>,
) -> Option<PreparedFrame> {
    let active_cfg = controller.active_config();
    let Some((_, confirmed_rev)) = controller.confirmed_stream() else {
        if let Ok(mut guard) = report.lock() {
            guard.dropped_pre_ready = guard.dropped_pre_ready.saturating_add(1);
        }
        return None;
    };
    if confirmed_rev != active_cfg.config_revision {
        if let Ok(mut guard) = report.lock() {
            guard.dropped_pre_ready = guard.dropped_pre_ready.saturating_add(1);
        }
        return None;
    }

    let Some(pose) = pose else {
        if let Ok(mut guard) = report.lock() {
            guard.dropped_no_pose = guard.dropped_no_pose.saturating_add(1);
        }
        return None;
    };

    let spatial_revision = mailbox.active_spatial_revision();
    if spatial_revision == 0 {
        return None;
    }

    let render_tracking = RuntimeTracking {
        session_id: pose.session_id,
        sequence: pose.sequence,
        source: TrackingSnapshot {
            observed_time: pose.observed_at_headset,
            pose_time: pose.pose_time_headset,
            target_display_time: pose.target_display_time_headset,
            reference_space_generation: pose.reference_space_generation,
            head: pose.head,
            controllers: [
                controllers[0].connected.then_some(ControllerPoseSample {
                    controller_id: snail_core::ControllerId::LEFT,
                    pose: controllers[0].sample,
                }),
                controllers[1].connected.then_some(ControllerPoseSample {
                    controller_id: snail_core::ControllerId::RIGHT,
                    pose: controllers[1].sample,
                }),
            ],
        },
        received_at_pc: pose.received_at_pc,
        observed_at_pc: pose.observed_at_pc,
        pose_time_pc: pose.pose_time_pc,
        target_display_time_pc: pose.target_display_time_pc,
        mapping_revision: pose.clock_mapping_revision,
        mapping_uncertainty: pose.mapping_uncertainty,
    };

    if let Err(err) = pre_encode_admit(
        render_tracking,
        source_time,
        source_time,
        min_send_lead_ms,
        live_pcvr_policy(),
    ) {
        record_admission_drop(report, err);
        return None;
    }

    Some(PreparedFrame {
        spatial_revision,
        confirmed_rev,
        pose,
        render_tracking,
    })
}

fn observe_encode_timings(
    latency: &Arc<Mutex<E2eLatencyHooks>>,
    timings: snail_gpu::CompositedEncodeTimings,
    encode_wall_ns: u64,
    submit_pair: Option<(&SubmitEyeMsg, &SubmitEyeMsg)>,
    source_time: TimestampNs,
) {
    if let Ok(mut lat) = latency.try_lock() {
        if let Some((l_msg, r_msg)) = submit_pair {
            let render_work = r_msg.render_work_ns.max(l_msg.render_work_ns);
            if render_work > 0 {
                lat.observe_vrclient_render_work(i64::try_from(render_work).unwrap_or(i64::MAX));
            }
            let submit_ts_pc = l_msg.submitted_at_pc_ns.min(r_msg.submitted_at_pc_ns);
            if submit_ts_pc > 0 {
                let ipc_wait = source_time.as_nanos() as i64 - submit_ts_pc;
                if ipc_wait >= 0 {
                    lat.observe_ipc_queue_to_encode(ipc_wait);
                }
            }
        }
        lat.observe_gpu_vk_compose(
            i64::try_from(
                timings
                    .vk_shader_gpu_ns
                    .unwrap_or(timings.vk_compose_wall_ns),
            )
            .unwrap_or(i64::MAX),
        );
        lat.observe_vaapi_encode(i64::try_from(timings.vaapi_encode_ns).unwrap_or(i64::MAX));
        lat.observe_capture_encode(i64::try_from(encode_wall_ns).unwrap_or(i64::MAX));
    }
}

#[allow(clippy::too_many_arguments)]
fn finish_publish_prepared(
    prepared: &PreparedFrame,
    codec: VideoCodec,
    au: &EncodedAccessUnit,
    last_published_frame: &mut Option<FrameId>,
    mailbox: &LiveVideoMailbox,
    now_pc: TimestampNs,
    min_send_lead_ms: u64,
    report: &Arc<Mutex<FrameHostReport>>,
) -> bool {
    let flags = match au.dependency {
        AccessUnitDependency::Independent => {
            FrameFlags::KEYFRAME.union(FrameFlags::REFERENCE_FRAME)
        }
        AccessUnitDependency::Reference | AccessUnitDependency::Discardable => {
            FrameFlags::REFERENCE_FRAME
        }
    };

    let live_frame = LiveEncodedFrame {
        spatial_revision: prepared.spatial_revision,
        codec,
        metadata: FrameMetadata {
            frame_id: au.frame_id,
            config_revision: prepared.confirmed_rev,
            source_time: au.source_time,
            target_display_time: prepared.pose.target_display_time_headset,
            render_pose_time: prepared.pose.pose_time_headset,
            render_pose: prepared.pose.head.pose,
            reference_space_generation: prepared.pose.reference_space_generation.get(),
            flags,
        },
        render_tracking: prepared.render_tracking,
        bytes: au.bytes.clone(),
    };

    if let Err(err) = admit_with_expected_codec(
        &live_frame,
        prepared.pose.session_id,
        Some(prepared.pose.reference_space_generation.get()),
        prepared.confirmed_rev,
        *last_published_frame,
        now_pc,
        min_send_lead_ms,
        codec,
        live_pcvr_policy(),
    ) {
        record_admission_drop(report, err);
        mailbox.request_idr();
        return false;
    }

    if mailbox.try_publish(live_frame) {
        *last_published_frame = Some(au.frame_id);
        if let Ok(mut guard) = report.lock() {
            guard.published_frames = guard.published_frames.saturating_add(1);
        }
        true
    } else {
        mailbox.request_idr();
        false
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::time::{SystemTime, UNIX_EPOCH};

    use snail_local_ipc::FrameIpcClient;

    use super::*;

    struct TempDir(PathBuf);
    impl TempDir {
        fn new(name: &str, mode: u32) -> Self {
            let suffix = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos();
            let dir =
                std::env::temp_dir().join(format!("{name}_{}_{}", std::process::id(), suffix));
            fs::create_dir_all(&dir).unwrap();
            fs::set_permissions(&dir, fs::Permissions::from_mode(mode)).unwrap();
            Self(dir)
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn dynamic_stream_controller_transitions_revisions_without_ending_session() {
        let sid = SessionId::new(17);
        let ctrl =
            DynamicStreamController::new(sid, 640, 360, 90_000, 8_000_000).expect("init ctrl");
        assert!(ctrl.confirmed_stream().is_none());
        let (init_cfg, init_fid) = ctrl.take_pending_stream_start().expect("initial start");
        assert_eq!(init_cfg.stream_id.get(), 1);
        assert_eq!(init_cfg.config_revision, 1);
        assert_eq!(init_fid.get(), 1);
        assert!(ctrl.confirm_stream_ready(StreamReady {
            sequence: Sequence::new(1),
            stream_id: StreamId::new(1).unwrap(),
            config_revision: 1,
        }));
        assert_eq!(
            ctrl.confirmed_stream(),
            Some((StreamId::new(1).unwrap(), 1))
        );

        let (cfg2, start2, fb2) = ctrl
            .request_reconfigure(1280, 720, 90_000, 14_000_000, FrameId::new(42), false)
            .expect("reconfigure");
        assert_eq!(cfg2.stream_id.get(), 2);
        assert_eq!(cfg2.config_revision, 2);
        assert_eq!(start2.stream_id.get(), 2);
        assert_eq!(start2.config_revision, 2);
        assert_eq!(start2.configuration.stream.width_pixels(), 2560);
        assert_eq!(start2.configuration.stream.height_pixels(), 720);
        assert_eq!(fb2.recommended_eye_width, 1280);
        assert_eq!(fb2.recommended_eye_height, 720);
        assert_eq!(ctrl.session_id(), sid);

        // Prior confirmed revision remains active until matching StreamReady is processed.
        assert!(!ctrl.confirm_stream_ready(StreamReady {
            sequence: Sequence::new(1),
            stream_id: StreamId::new(1).unwrap(),
            config_revision: 1,
        }));
        assert_eq!(
            ctrl.confirmed_stream(),
            Some((StreamId::new(1).unwrap(), 1))
        );
        assert!(ctrl.confirm_stream_ready(StreamReady {
            sequence: Sequence::new(2),
            stream_id: StreamId::new(2).unwrap(),
            config_revision: 2,
        }));
        assert_eq!(
            ctrl.confirmed_stream(),
            Some((StreamId::new(2).unwrap(), 2))
        );
    }

    #[test]
    fn frame_host_requires_0700_dir_and_live_reconfigure_updates_vaapi_and_client_feedback() {
        let bad = TempDir::new("snailxr_fh_bad", 0o755);
        let pose_slot = Arc::new(LatestPoseInputSlot::default());
        let mailbox = LiveVideoMailbox::default();
        let ctrl = DynamicStreamController::new_preconfirmed(
            SessionId::new(9),
            640,
            360,
            90_000,
            8_000_000,
        )
        .unwrap();
        assert!(FrameIpcHostService::start(
            FrameHostConfig {
                frame_socket: bad.0.join("frame.sock"),
                render_node: PathBuf::from("/dev/dri/renderD128"),
                initial_eye_width: 640,
                initial_eye_height: 360,
                refresh_millihz: 90_000,
                bitrate_bps: 8_000_000,
                codec: CodecId::AVC,
                min_send_lead_ms: 8,
                standalone_preconfirmed: true,
                auto_drs: false,
                resample_quality: ResampleQuality::Lanczos2Cas,
                auto_drs_min_scale_mille: 500,
                auto_drs_max_scale_mille: 1_000,
                desktop: None,
                streamers: None,
            },
            pose_slot.clone(),
            mailbox.clone(),
            ctrl.clone(),
        )
        .is_err());

        let priv_dir = TempDir::new("snailxr_fh_ok", 0o700);
        let frame_sock = priv_dir.0.join("frame.sock");
        let host = FrameIpcHostService::start(
            FrameHostConfig {
                frame_socket: frame_sock.clone(),
                render_node: PathBuf::from("/dev/dri/renderD128"),
                initial_eye_width: 640,
                initial_eye_height: 360,
                refresh_millihz: 90_000,
                bitrate_bps: 8_000_000,
                codec: CodecId::AVC,
                min_send_lead_ms: 8,
                standalone_preconfirmed: true,
                auto_drs: true,
                resample_quality: ResampleQuality::Lanczos2Cas,
                auto_drs_min_scale_mille: 500,
                auto_drs_max_scale_mille: 1_000,
                desktop: None,
                streamers: None,
            },
            pose_slot,
            mailbox,
            ctrl.clone(),
        )
        .expect("start FrameIpcHostService on VA-API node");

        let client = FrameIpcClient::connect_timeout(&frame_sock, Duration::from_secs(1))
            .expect("connect FrameIpcClient");
        let _ = client.set_nonblocking(false);
        let fb1 = client
            .recv_feedback()
            .expect("recv initial feedback")
            .unwrap();
        assert_eq!(fb1.config_revision, 1);
        assert_eq!(fb1.recommended_eye_width, 640);
        assert_eq!(fb1.recommended_eye_height, 360);

        let start2 = host
            .reconfigure(1280, 720, 90_000, 12_000_000)
            .expect("live reconfigure 1280x720");
        assert_eq!(start2.stream_id.get(), 2);
        assert_eq!(start2.config_revision, 2);
        let fb2 = client.recv_feedback().expect("recv feedback 2").unwrap();
        assert_eq!(fb2.config_revision, 2);
        assert_eq!(fb2.recommended_eye_width, 1280);
        assert_eq!(fb2.recommended_eye_height, 720);

        // Level 2 manual DRS scale keeps config_revision=2 intact while scaling render target + CAS.
        let drs_fb = host
            .set_drs_control(None, Some(700))
            .expect("apply 700‰ manual DRS scale");
        assert_eq!(drs_fb.config_revision, 2);
        assert_eq!(drs_fb.recommended_eye_width, 896);
        assert_eq!(drs_fb.recommended_eye_height, 504);
        assert_eq!(drs_fb.sharpness_mille, 450);
        assert_eq!(drs_fb.mip_lod_bias_mille, -390);
        let fb_drs_wire = client.recv_feedback().expect("recv DRS feedback").unwrap();
        assert_eq!(fb_drs_wire, drs_fb);

        let start3 = host
            .reconfigure(960, 540, 90_000, 10_000_000)
            .expect("live reconfigure 960x540");
        assert_eq!(start3.stream_id.get(), 3);
        assert_eq!(start3.config_revision, 3);
        let fb3 = client.recv_feedback().expect("recv feedback 3").unwrap();
        assert_eq!(fb3.config_revision, 3);
        assert_eq!(fb3.recommended_eye_width, 960);
        assert_eq!(fb3.recommended_eye_height, 540);
        assert_eq!(fb3.sharpness_mille, 0);

        // Narrowing DRS bounds below 100 % clamps the active render target immediately,
        // and a subsequent stream reconfigure starts at the clamped ceiling (750‰).
        let bounds_fb = host
            .set_drs_bounds(600, 750)
            .expect("set DRS bounds 600..750‰");
        assert_eq!(bounds_fb.recommended_eye_width, 720);
        assert_eq!(bounds_fb.recommended_eye_height, 400);
        assert_eq!(
            client
                .recv_feedback()
                .expect("recv bounds feedback")
                .unwrap(),
            bounds_fb
        );
        let resample_fb = host
            .set_resample_quality(ResampleQuality::BilinearCas)
            .expect("set resample quality");
        assert_eq!(
            client
                .recv_feedback()
                .expect("recv resample feedback")
                .unwrap(),
            resample_fb
        );
        let start4 = host
            .reconfigure(640, 360, 90_000, 8_000_000)
            .expect("live reconfigure 640x360 with 600..750‰ bounds");
        assert_eq!(start4.config_revision, 4);
        let fb4 = client.recv_feedback().expect("recv feedback 4").unwrap();
        assert_eq!(fb4.config_revision, 4);
        assert_eq!(fb4.recommended_eye_width, 480);
        assert_eq!(fb4.recommended_eye_height, 264);

        drop(client);
        let rep = host.shutdown().expect("shutdown host");
        assert_eq!(rep.reconfigurations, 3);
        assert!(!frame_sock.exists());
    }

    #[test]
    fn drs_sample_filter_ignores_startup_warmup_and_loading_stalls_then_enforces_700_floor() {
        let mut drs_cfg = AutoDrsConfig::for_refresh_rate_millihz(72_000).unwrap();
        drs_cfg.min_scale = RenderScaleMille::new(700).unwrap();
        let mut ctrl = AutoDrsController::new(drs_cfg).unwrap();
        let mut filter = DrsSampleFilter::for_refresh_rate_millihz(72_000);
        let budget_ns = drs_cfg.frame_budget_ns;

        // 3s startup warmup at 72 Hz = 216 overloaded/loading frames must not downscale.
        for _ in 0..216 {
            let sample = DrsBudgetSample::new(budget_ns * 2, true);
            if filter.accept(&mut ctrl, sample, Some(budget_ns)) {
                let _ = ctrl.observe(sample);
            }
        }
        assert_eq!(ctrl.current_scale().get(), 1_000);

        // One overload window, followed by a >3x budget loading stall, discards streaks.
        for _ in 0..drs_cfg.window_frames {
            let sample = DrsBudgetSample::new((budget_ns * 95) / 100, false);
            assert!(filter.accept(&mut ctrl, sample, Some(budget_ns)));
            let _ = ctrl.observe(sample);
        }
        let stall = DrsBudgetSample::new(budget_ns * 4, true);
        assert!(!filter.accept(&mut ctrl, stall, Some(budget_ns * 4)));
        for _ in 0..drs_cfg.window_frames {
            assert!(!filter.accept(
                &mut ctrl,
                DrsBudgetSample::new((budget_ns * 95) / 100, false),
                Some(budget_ns)
            ));
        }
        assert_eq!(ctrl.current_scale().get(), 1_000);

        // Sustained genuine GPU saturation after settle steps down 1000 -> 850 -> 700 and holds at 700‰.
        for _ in 0..(drs_cfg.window_frames * 20) {
            let sample = DrsBudgetSample::new((budget_ns * 105) / 100, false);
            if filter.accept(&mut ctrl, sample, Some(budget_ns)) {
                let _ = ctrl.observe(sample);
            }
        }
        assert_eq!(ctrl.current_scale().get(), 700);
    }

    #[test]
    fn disabling_auto_drs_restores_target_scale_and_preserves_manual_scale_on_rebase() {
        let mut drs = HostDrsState::new(&FrameHostConfig {
            frame_socket: PathBuf::from("/tmp/unused.sock"),
            render_node: PathBuf::from("/dev/dri/renderD128"),
            initial_eye_width: 1_600,
            initial_eye_height: 1_792,
            refresh_millihz: 72_000,
            bitrate_bps: 70_000_000,
            codec: CodecId::HEVC,
            min_send_lead_ms: 4,
            standalone_preconfirmed: true,
            auto_drs: true,
            resample_quality: ResampleQuality::Lanczos2Cas,
            auto_drs_min_scale_mille: 700,
            auto_drs_max_scale_mille: 1_000,
            desktop: None,
            streamers: None,
        })
        .expect("init HostDrsState");

        let cfg = drs.controller.config();
        let budget_ns = cfg.frame_budget_ns;
        // Drive Auto-DRS down to the 700‰ floor under sustained overload.
        for _ in 0..(cfg.window_frames * 20) {
            let sample = DrsBudgetSample::new((budget_ns * 105) / 100, false);
            if drs
                .sample_filter
                .accept(&mut drs.controller, sample, Some(budget_ns))
            {
                let _ = drs.controller.observe(sample);
            }
        }
        assert_eq!(drs.controller.current_scale().get(), 700);

        // Turning Auto-DRS off must immediately restore the 1000‰ target scale and Bypass filter.
        let (scale, rec) = drs.set_auto_enabled(false).expect("disable Auto-DRS");
        assert!(drs.controller.is_paused());
        assert_eq!(scale.get(), 1_000);
        assert_eq!(drs.controller.current_scale().get(), 1_000);
        assert_eq!(rec.filter, SamplingFilter::Bypass);
        assert_eq!(rec.sharpness_mille, 0);

        let stream_ctrl =
            DynamicStreamController::new(SessionId::new(1), 1_600, 1_792, 72_000, 70_000_000)
                .expect("DynamicStreamController");

        // While paused, setting a manual 850‰ scale persists across a mode-switch rebase
        // (reset_manual_scale = false), while an explicit stream reconfigure resets to 1000‰.
        let (manual, _) = drs.set_manual_scale(850).expect("set manual 850‰");
        assert_eq!(manual.get(), 850);
        drs.rebase(1_600, 1_792, 72_000, false, &stream_ctrl)
            .expect("mode-switch rebase");
        assert!(drs.controller.is_paused());
        assert_eq!(drs.controller.current_scale().get(), 850);

        // Re-enabling Auto-DRS and then disabling it restores the 850‰ user target.
        let _ = drs.set_auto_enabled(true).expect("re-enable Auto-DRS");
        for _ in 0..(cfg.window_frames * 20) {
            let sample = DrsBudgetSample::new((budget_ns * 105) / 100, false);
            if drs
                .sample_filter
                .accept(&mut drs.controller, sample, Some(budget_ns))
            {
                let _ = drs.controller.observe(sample);
            }
        }
        assert_eq!(drs.controller.current_scale().get(), 700);
        let (restored, _) = drs.set_auto_enabled(false).expect("disable Auto-DRS again");
        assert_eq!(restored.get(), 850);

        // Explicit stream reconfigure resets target scale back to 1000‰.
        drs.rebase(1_824, 2_048, 90_000, true, &stream_ctrl)
            .expect("reconfigure rebase");
        assert_eq!(drs.controller.current_scale().get(), 1_000);
    }

    #[test]
    fn overlay_transform_composition_resolves_head_controller_and_stage_spaces() {
        let mut hmd = Pose::IDENTITY;
        hmd.position = [0.5, 1.7, -0.2];
        let mut ctrls = [TouchPlusControllerState::DISCONNECTED; 2];
        ctrls[0].connected = true;
        ctrls[0].sample.pose.position = [-0.2, 1.1, -0.4];

        let head_msg = OverlayLayerMsg {
            slot: 0,
            visible: true,
            transform_mode: OVERLAY_TRANSFORM_HEAD_RELATIVE,
            image_id: 1,
            sort_order: 1,
            width_meters: 2.0,
            color_rgba: [1.0; 4],
            uv_bounds: [0.0, 0.0, 1.0, 1.0],
            position: [0.0, 0.0, -1.5],
            orientation: [0.0, 0.0, 0.0, 1.0],
            texel_aspect: 0.5,
            flags: 0,
        };
        let qh = resolve_overlay_quad(&head_msg, &hmd, &ctrls);
        assert_eq!(qh.center, [0.5, 1.7, -1.7]);
        assert!((qh.u_axis[0] - 1.0).abs() < 1e-5); // half_w = 1.0 -> inv = 1.0
        assert!((qh.v_axis[1] - 2.0).abs() < 1e-5); // half_h = 0.5 -> inv = 2.0

        let seated_msg = OverlayLayerMsg {
            transform_mode: OVERLAY_TRANSFORM_ABSOLUTE_SEATED,
            position: [0.0, 0.0, -1.0],
            ..head_msg
        };
        let qs = resolve_overlay_quad(&seated_msg, &hmd, &ctrls);
        assert_eq!(qs.center, [0.0, 1.6, -1.0]);

        let ctrl_msg = OverlayLayerMsg {
            transform_mode: OVERLAY_TRANSFORM_LEFT_CONTROLLER,
            position: [0.0, 0.1, 0.0],
            ..head_msg
        };
        let qc = resolve_overlay_quad(&ctrl_msg, &hmd, &ctrls);
        assert_eq!(qc.center, [-0.2, 1.2, -0.4]);
    }

    /// A fresh head pose, 70 ms before its display time.
    fn test_head_pose(sequence: u32) -> PoseUpdate {
        let now_pc = SystemMonotonicClock.now().unwrap();
        let headset = |ns| TimestampNs::new(snail_core::ClockDomain::Headset, ns);
        PoseUpdate {
            source: snail_local_ipc::PoseSource::QuestM6,
            source_space_id: 1,
            session_id: SessionId::new(1),
            sequence,
            reference_space_generation: snail_core::ReferenceSpaceGeneration::INITIAL,
            clock_mapping_revision: 1,
            spatial_transform_revision: 1,
            observed_at_headset: headset(10_000_000),
            pose_time_headset: headset(10_000_000),
            target_display_time_headset: headset(80_000_000),
            received_at_pc: now_pc,
            observed_at_pc: now_pc,
            pose_time_pc: now_pc,
            target_display_time_pc: TimestampNs::new(
                snail_core::ClockDomain::Pc,
                now_pc.as_nanos() + 70_000_000,
            ),
            mapping_uncertainty: snail_core::DurationNs::new(100_000),
            head: snail_core::PoseSample {
                pose: Pose {
                    position: [0.0, 1.6, 0.0],
                    ..Pose::IDENTITY
                },
                validity: snail_core::PoseValidity {
                    position: snail_core::PoseComponentState::Tracked,
                    orientation: snail_core::PoseComponentState::Tracked,
                    linear_velocity_valid: false,
                    angular_velocity_valid: false,
                },
                predicted: false,
            },
        }
    }

    /// A stand-in for `snail-capture`: one 640x360 monitor (CRTC 42, 60 Hz)
    /// whose linear buffer it registers on `Start` and then shows every
    /// 20 ms. Returns every request it received.
    fn fake_capture_helper(
        listener: snail_local_ipc::CaptureListener,
    ) -> thread::JoinHandle<Vec<snail_local_ipc::CaptureRequest>> {
        use snail_local_ipc::{
            BufferInfo, BufferKind, CaptureEvent, CaptureFrame, CaptureRequest, OutputInfo,
        };
        thread::spawn(move || {
            let gpu = snail_gpu::GpuDevice::create_external().unwrap();
            let pixels: Vec<u8> = (0..640 * 360).flat_map(|_| [30_u8, 160, 90, 255]).collect();
            let buffer =
                snail_gpu::ExportedDmaBufRgba::create_and_upload(&gpu, 640, 360, &pixels).unwrap();
            assert!(listener.poll_readable(5_000), "frame host never connected");
            let conn = listener.accept().unwrap();
            let mut requests = Vec::new();
            let mut capturing = false;
            let mut sequence = 0_u64;
            // Sends fail once the frame host has gone; the requests it queued
            // before are still read, so the log is complete.
            let send = |event: &CaptureEvent| {
                let _ = conn.send(event);
            };
            loop {
                match conn.recv_request(true) {
                    Ok(Some(request)) => {
                        requests.push(request);
                        match request {
                            CaptureRequest::ListOutputs => {
                                let info = OutputInfo {
                                    crtc_id: 42,
                                    name: "DP-1".into(),
                                    active: true,
                                    width: 640,
                                    height: 360,
                                    refresh_millihz: 60_000,
                                };
                                send(&CaptureEvent::Output {
                                    index: 0,
                                    count: 1,
                                    info,
                                });
                                send(&CaptureEvent::OutputsDone { count: 1 });
                            }
                            CaptureRequest::Start { .. } => {
                                let (msg, fd) = buffer.export_dmabuf(1).unwrap();
                                let info = BufferInfo {
                                    buffer_id: 1,
                                    kind: BufferKind::Frame,
                                    width: 640,
                                    height: 360,
                                    drm_format: u32::from_le_bytes(*b"AB24"),
                                    modifier: 0,
                                    plane_count: 1,
                                    offsets: msg.offsets,
                                    pitches: msg.strides,
                                    size: msg.mem_size,
                                };
                                send(&CaptureEvent::Register { info, fd });
                                capturing = true;
                            }
                            CaptureRequest::Stop => capturing = false,
                        }
                    }
                    // Read every queued request before pacing the next frame.
                    Ok(None) => return requests,
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                    Err(_) => return requests,
                }
                if conn.poll_readable(0) {
                    continue;
                }
                if capturing {
                    sequence += 1;
                    let frame = CaptureFrame {
                        sequence,
                        crtc_id: 42,
                        buffer_id: 1,
                        vblank_ns: sequence * 16_666_667,
                        skipped_vblanks: 0,
                        source: [0, 0, 640, 360],
                        cursor_buffer_id: 0,
                        cursor_position: [0, 0],
                        hidden_overlays: 0,
                        flags: snail_local_ipc::FRAME_FLAG_CONTENT_CHANGED,
                    };
                    send(&CaptureEvent::Frame(frame));
                }
                thread::sleep(Duration::from_millis(20));
            }
        })
    }

    #[test]
    fn without_a_vr_app_a_desktop_session_streams_the_captured_monitor() {
        let render_node = PathBuf::from("/dev/dri/renderD128");
        if !render_node.exists() || snail_gpu::GpuDevice::create_external().is_err() {
            return;
        }
        let dir = TempDir::new("snailxr_desktop", 0o700);
        let capture_socket = dir.0.join("capture.sock");
        let helper =
            fake_capture_helper(snail_local_ipc::CaptureListener::bind(&capture_socket).unwrap());
        let link = Arc::new(DesktopLink::default());
        let pose_slot = Arc::new(LatestPoseInputSlot::default());
        let mailbox = LiveVideoMailbox::default();
        assert!(mailbox.activate_spatial_revision(1));
        let ctrl = DynamicStreamController::new_preconfirmed(
            SessionId::new(1),
            320,
            240,
            90_000,
            4_000_000,
        )
        .unwrap();
        let frame_socket = dir.0.join("frame.sock");
        let host = FrameIpcHostService::start(
            FrameHostConfig {
                frame_socket: frame_socket.clone(),
                render_node,
                initial_eye_width: 320,
                initial_eye_height: 240,
                refresh_millihz: 90_000,
                bitrate_bps: 4_000_000,
                codec: CodecId::AVC,
                min_send_lead_ms: 10,
                standalone_preconfirmed: true,
                auto_drs: false,
                resample_quality: ResampleQuality::BilinearCas,
                auto_drs_min_scale_mille: 700,
                auto_drs_max_scale_mille: 1_000,
                desktop: Some(DesktopHostConfig {
                    capture_socket,
                    link: Arc::clone(&link),
                }),
                streamers: None,
            },
            pose_slot.clone(),
            mailbox.clone(),
            Arc::clone(&ctrl),
        )
        .unwrap();
        let wait_for = |what: &str, done: &dyn Fn() -> bool| {
            let deadline = Instant::now() + Duration::from_secs(5);
            while !done() {
                assert!(Instant::now() < deadline, "timed out waiting for {what}");
                thread::sleep(Duration::from_millis(10));
            }
        };

        // The monitor is listed, but a headset without DESKTOP_V1 keeps
        // the immersive stream.
        wait_for("the source list", &|| link.listing_since(0).is_some());
        let listing = link.listing_since(0).unwrap();
        assert_eq!(listing.sources.len(), 1);
        assert_eq!(listing.sources[0].name, "DP-1");
        assert_eq!(listing.active, Some(42));
        thread::sleep(Duration::from_millis(100));
        assert_eq!(ctrl.active_config().content, StreamContent::Immersive);

        // A desktop session: mono 640x360 at the monitor's 60 Hz.
        link.set_session_desktop(true);
        wait_for("the desktop stream", &|| {
            ctrl.active_config().content == StreamContent::Desktop { source_id: 42 }
        });
        let active = ctrl.active_config();
        assert_eq!((active.eye_width * 2, active.eye_height), (640, 360));
        assert_eq!(active.refresh_millihz, 60_000);
        assert_eq!(
            active.protocol_configuration().unwrap().view_layout,
            ViewLayout::Mono
        );
        let sequence = std::sync::atomic::AtomicU32::new(1);
        wait_for("a published desktop frame", &|| {
            let next = sequence.fetch_add(1, Ordering::Relaxed);
            pose_slot.try_publish_head(test_head_pose(next)).ok();
            host.report().published_frames > 0
        });
        assert!(link.in_desktop());
        let frame = mailbox.try_take().expect("desktop frame in the mailbox");
        assert_eq!(frame.metadata.config_revision, active.config_revision);

        // A VR app connects: its stream replaces the desktop, and the desktop
        // comes back when it leaves.
        let game = FrameIpcClient::connect_timeout(&frame_socket, Duration::from_secs(1)).unwrap();
        wait_for("the game's stream", &|| {
            ctrl.active_config().content == StreamContent::Immersive
        });
        assert_eq!(ctrl.active_config().eye_width, 320);
        drop(game);
        wait_for("the desktop again", &|| {
            ctrl.active_config().content == StreamContent::Desktop { source_id: 42 }
        });

        // Changing the immersive settings meanwhile is kept for later.
        let start = host.reconfigure(400, 300, 72_000, 6_000_000).unwrap();
        assert_eq!(start.content, StreamContent::Desktop { source_id: 42 });
        assert_eq!(ctrl.active_config().refresh_millihz, 60_000);

        // The session ends: back to the immersive stream it asked for.
        link.set_session_desktop(false);
        wait_for("the immersive stream", &|| {
            ctrl.active_config().content == StreamContent::Immersive
        });
        let active = ctrl.active_config();
        assert_eq!((active.eye_width, active.eye_height), (400, 300));
        assert_eq!(active.refresh_millihz, 72_000);
        assert!(!link.in_desktop());

        let report = host.shutdown().unwrap();
        assert!(report.desktop_frames >= 1);
        assert_eq!(report.desktop_switches, 4);
        assert_eq!(report.encode_errors, 0);
        let requests = helper.join().unwrap();
        use snail_local_ipc::CaptureRequest;
        assert_eq!(requests.first(), Some(&CaptureRequest::ListOutputs));
        let starts = requests
            .iter()
            .filter(|request| {
                **request
                    == CaptureRequest::Start {
                        crtc_id: 42,
                        max_fps: 60,
                    }
            })
            .count();
        assert_eq!(
            starts, 2,
            "capture stops for the game and resumes: {requests:?}"
        );
        assert_eq!(requests.last(), Some(&CaptureRequest::Stop));
    }

    #[test]
    fn host_service_renders_idle_fade_skybox_and_overlay_without_scene_submit() {
        let render_node = PathBuf::from("/dev/dri/renderD128");
        if !render_node.exists() || snail_gpu::GpuDevice::create_external().is_err() {
            return;
        }
        let dir = TempDir::new("snailxr_idle_ov", 0o700);
        let frame_sock = dir.0.join("frame.sock");
        let pose_slot = Arc::new(LatestPoseInputSlot::default());
        let mailbox = LiveVideoMailbox::default();
        assert!(mailbox.activate_spatial_revision(1));
        let cfg = FrameHostConfig {
            frame_socket: frame_sock.clone(),
            render_node,
            initial_eye_width: 320,
            initial_eye_height: 240,
            refresh_millihz: 90_000,
            bitrate_bps: 4_000_000,
            codec: CodecId::AVC,
            auto_drs: false,
            auto_drs_min_scale_mille: 700,
            auto_drs_max_scale_mille: 1_000,
            desktop: None,
            min_send_lead_ms: 10,
            resample_quality: ResampleQuality::BilinearCas,
            standalone_preconfirmed: true,
            streamers: None,
        };
        let ctrl = DynamicStreamController::new_preconfirmed(
            SessionId::new(1),
            320,
            240,
            90_000,
            4_000_000,
        )
        .unwrap();
        let host = FrameIpcHostService::start(cfg, pose_slot.clone(), mailbox.clone(), ctrl)
            .expect("start FrameIpcHostService");

        let now_pc = SystemMonotonicClock.now().unwrap();
        let head = PoseUpdate {
            source: snail_local_ipc::PoseSource::QuestM6,
            source_space_id: 1,
            session_id: SessionId::new(1),
            sequence: 1,
            reference_space_generation: snail_core::ReferenceSpaceGeneration::INITIAL,
            clock_mapping_revision: 1,
            spatial_transform_revision: 1,
            observed_at_headset: TimestampNs::new(snail_core::ClockDomain::Headset, 10_000_000),
            pose_time_headset: TimestampNs::new(snail_core::ClockDomain::Headset, 10_000_000),
            target_display_time_headset: TimestampNs::new(
                snail_core::ClockDomain::Headset,
                80_000_000,
            ),
            received_at_pc: now_pc,
            observed_at_pc: now_pc,
            pose_time_pc: now_pc,
            target_display_time_pc: TimestampNs::new(
                snail_core::ClockDomain::Pc,
                now_pc.as_nanos() + 70_000_000,
            ),
            mapping_uncertainty: snail_core::DurationNs::new(100_000),
            head: snail_core::PoseSample {
                pose: Pose {
                    position: [0.0, 1.6, 0.0],
                    ..Pose::IDENTITY
                },
                validity: snail_core::PoseValidity {
                    position: snail_core::PoseComponentState::Tracked,
                    orientation: snail_core::PoseComponentState::Tracked,
                    linear_velocity_valid: false,
                    angular_velocity_valid: false,
                },
                predicted: false,
            },
        };
        pose_slot.try_publish_head(head).unwrap();

        let client = FrameIpcClient::connect_timeout(&frame_sock, Duration::from_secs(1)).unwrap();
        let _ = client.recv_feedback().unwrap();

        let rgba = vec![240_u8; 8 * 8 * 4];
        let fd = snail_local_ipc::create_raw_rgba_memfd(&rgba).unwrap();
        let img_id = 0x8000_0000_0000_0010_u64;
        client
            .upload_raw_image(
                snail_local_ipc::UploadRawImageMsg {
                    image_id: img_id,
                    width: 8,
                    height: 8,
                    mem_size: rgba.len() as u64,
                },
                &fd,
                false,
            )
            .unwrap();
        client
            .update_overlay_layer(
                OverlayLayerMsg {
                    slot: 0,
                    visible: true,
                    transform_mode: OVERLAY_TRANSFORM_HEAD_RELATIVE,
                    image_id: img_id,
                    sort_order: 1,
                    width_meters: 1.5,
                    color_rgba: [1.0, 1.0, 1.0, 1.0],
                    uv_bounds: [0.0, 0.0, 1.0, 1.0],
                    position: [0.0, 0.0, -1.5],
                    orientation: [0.0, 0.0, 0.0, 1.0],
                    texel_aspect: 1.0,
                    flags: 0,
                },
                false,
            )
            .unwrap();
        client
            .update_compositor_visuals(
                CompositorVisualsMsg {
                    skybox_count: 0,
                    rendering_suspended: true,
                    scene_fade_rgba: [0.0, 0.0, 0.0, 0.9],
                    bg_fade_rgba: [0.0; 4],
                    grid_alpha: 0.7,
                    skybox_image_ids: [0; 6],
                },
                false,
            )
            .unwrap();

        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            if host.report().published_frames > 0 {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }

        let rep = host.shutdown().unwrap();
        assert!(rep.registered_images >= 1);
        assert!(rep.encoded_frames >= 1);
        assert!(rep.published_frames >= 1);
        assert_eq!(rep.encode_errors, 0);
        assert!(mailbox.try_take().is_some());
    }

    #[test]
    fn controller_negotiates_refresh_down_and_restores_on_higher_headset_limit() {
        let ctrl = DynamicStreamController::new(SessionId::new(1), 1280, 1280, 90_000, 30_000_000)
            .unwrap();
        assert_eq!(ctrl.active_config().refresh_millihz, 90_000);

        // Quest 3S defaults to 72 Hz: controller clamps active & pending StreamStart.
        assert_eq!(
            ctrl.negotiate_refresh_millihz(72_000).unwrap(),
            Some(72_000)
        );
        assert_eq!(ctrl.active_config().refresh_millihz, 72_000);
        assert_eq!(ctrl.current_feedback(0, 0).active_refresh_millihz, 72_000);

        // Live Desktop & Immersive reconfigures at 90 Hz stay clamped to the 72 Hz headset ceiling.
        let (desk_cfg, _, _) = ctrl
            .request_reconfigure_with_content(
                960,
                1080,
                90_000,
                50_000_000,
                FrameId::new(10),
                false,
                StreamContent::Desktop { source_id: 1 },
            )
            .unwrap();
        assert_eq!(desk_cfg.refresh_millihz, 72_000);
        let (imm_cfg, _, _) = ctrl
            .request_reconfigure_with_content(
                1280,
                1280,
                90_000,
                70_000_000,
                FrameId::new(20),
                false,
                StreamContent::Immersive,
            )
            .unwrap();
        assert_eq!(imm_cfg.refresh_millihz, 72_000);

        // Reconnecting with a 120 Hz headset restores only up to server ceiling (90 Hz).
        assert_eq!(
            ctrl.negotiate_refresh_millihz(120_000).unwrap(),
            Some(90_000)
        );
        assert_eq!(ctrl.active_config().refresh_millihz, 90_000);
        assert_eq!(ctrl.negotiate_refresh_millihz(90_000).unwrap(), None);
    }

    #[test]
    fn latest_frame_drain_drops_stale_eye_pairs_and_preserves_control_order() {
        let dir = TempDir::new("snailxr_fx3_drain", 0o700);
        let sock = dir.0.join("frame.sock");
        let listener = FrameIpcListener::bind(&sock).unwrap();
        let client = FrameIpcClient::connect_timeout(&sock, Duration::from_secs(1)).unwrap();
        let server_conn = listener.accept().unwrap();
        server_conn.set_nonblocking(true).unwrap();

        let make_eye = |frame_id: u64, eye: u8, image_id: u64| SubmitEyeMsg {
            frame_id,
            eye,
            image_id,
            uv_bounds: [0.0, 0.0, 1.0, 1.0],
            pose_sequence: frame_id as u32,
            submitted_at_pc_ns: 1_000_000 + frame_id as i64,
            has_acquire_sync_fd: false,
            render_work_ns: 0,
            deadline_missed: false,
        };

        // Send a burst of 3 complete stereo pairs interleaved with control updates.
        client
            .update_overlay_layer(
                OverlayLayerMsg {
                    slot: 0,
                    visible: true,
                    transform_mode: OVERLAY_TRANSFORM_HEAD_RELATIVE,
                    image_id: 99,
                    sort_order: 1,
                    width_meters: 1.0,
                    color_rgba: [1.0; 4],
                    uv_bounds: [0.0, 0.0, 1.0, 1.0],
                    position: [0.0, 0.0, -1.0],
                    orientation: [0.0, 0.0, 0.0, 1.0],
                    texel_aspect: 1.0,
                    flags: 0,
                },
                false,
            )
            .unwrap();
        client.submit_eye(make_eye(1, 0, 10), None, false).unwrap();
        client.submit_eye(make_eye(1, 1, 11), None, false).unwrap();
        client.submit_eye(make_eye(2, 0, 20), None, false).unwrap();
        client.submit_eye(make_eye(2, 1, 21), None, false).unwrap();
        client
            .update_compositor_visuals(
                CompositorVisualsMsg {
                    skybox_count: 0,
                    rendering_suspended: false,
                    scene_fade_rgba: [0.0; 4],
                    bg_fade_rgba: [0.0; 4],
                    grid_alpha: 0.25,
                    skybox_image_ids: [0; 6],
                },
                false,
            )
            .unwrap();
        client.submit_eye(make_eye(3, 0, 30), None, false).unwrap();
        client.submit_eye(make_eye(3, 1, 31), None, false).unwrap();

        let mut pending_left = None;
        let mut pending_right = None;
        let mut controls = Vec::new();
        let batch =
            drain_frame_ipc_messages(&server_conn, &mut pending_left, &mut pending_right, |msg| {
                controls.push(match msg {
                    FrameClientMessage::OverlayLayer(_) => "overlay",
                    FrameClientMessage::CompositorVisuals(_) => "visuals",
                    _ => "other",
                });
            });

        assert!(batch.progressed);
        assert!(!batch.disconnected);
        assert_eq!(controls, vec!["overlay", "visuals"]);
        assert_eq!(batch.submitted_eyes, 6);
        assert_eq!(batch.stale_pairs_dropped, 2);
        assert_eq!(batch.released_stale_image_ids, vec![11, 21]);
        let ((l_msg, _), (r_msg, _)) = batch.latest_pair.expect("latest pair present");
        assert_eq!((l_msg.image_id, r_msg.image_id), (30, 31));
        assert!(pending_left.is_none() && pending_right.is_none());
    }

    #[test]
    fn lookup_render_pose_checks_slot_history_before_falling_back() {
        let make_pose = |seq: u32, x: f32| PoseUpdate {
            source: snail_local_ipc::PoseSource::SyntheticAppSpace,
            source_space_id: 1,
            session_id: snail_core::SessionId::new(7),
            sequence: seq,
            reference_space_generation: snail_core::ReferenceSpaceGeneration::INITIAL,
            clock_mapping_revision: 1,
            spatial_transform_revision: 1,
            observed_at_headset: TimestampNs::new(snail_core::ClockDomain::Headset, 1_000),
            pose_time_headset: TimestampNs::new(snail_core::ClockDomain::Headset, 2_000),
            target_display_time_headset: TimestampNs::new(snail_core::ClockDomain::Headset, 12_000),
            received_at_pc: TimestampNs::new(snail_core::ClockDomain::Pc, 10_000),
            observed_at_pc: TimestampNs::new(snail_core::ClockDomain::Pc, 10_100),
            pose_time_pc: TimestampNs::new(snail_core::ClockDomain::Pc, 11_000),
            target_display_time_pc: TimestampNs::new(snail_core::ClockDomain::Pc, 22_000),
            mapping_uncertainty: snail_core::DurationNs::new(100_000),
            head: snail_core::PoseSample {
                pose: snail_core::Pose {
                    position: [x, 0.0, 0.0],
                    ..snail_core::Pose::IDENTITY
                },
                validity: snail_core::PoseValidity {
                    position: snail_core::PoseComponentState::Tracked,
                    orientation: snail_core::PoseComponentState::Tracked,
                    linear_velocity_valid: true,
                    angular_velocity_valid: true,
                },
                predicted: false,
            },
        };

        let slot = LatestPoseInputSlot::default();
        for seq in 1..=4 {
            slot.try_publish_head(make_pose(seq, seq as f32)).unwrap();
        }
        // Local history only sampled sequence 1 and 4 (missed 2 and 3).
        let mut local: [Option<PoseUpdate>; POSE_HISTORY_LEN] = [None; POSE_HISTORY_LEN];
        local[0] = Some(make_pose(1, 1.0));
        local[1] = Some(make_pose(4, 4.0));

        // Exact hit in local history.
        let (found, fb) = lookup_render_pose(&local, 1, |s| slot.head_pose_by_sequence(s));
        assert!(!fb);
        assert_eq!(found.unwrap().head.pose.position[0], 1.0);

        // Missed locally, recovered exactly from the slot's ring without fallback.
        let (found, fb) = lookup_render_pose(&local, 3, |s| slot.head_pose_by_sequence(s));
        assert!(!fb);
        assert_eq!(found.unwrap().head.pose.position[0], 3.0);

        // Unknown sequence falls back to latest cached pose and flags fallback.
        let (found, fb) = lookup_render_pose(&local, 99, |s| slot.head_pose_by_sequence(s));
        assert!(fb);
        assert_eq!(found.unwrap().sequence, 4);

        // Sequence 0 stamps Identity without fallback.
        let (found, fb) = lookup_render_pose(&local, 0, |s| slot.head_pose_by_sequence(s));
        assert!(!fb);
        assert_eq!(found.unwrap().head.pose, snail_core::Pose::IDENTITY);
    }
}
