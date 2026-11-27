//! Bounded M6 Quest tracking handoff and network worker.

use std::collections::VecDeque;
use std::fmt;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex, TryLockError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use snail_core::{
    Capabilities, ClockDomain, ControllerInputSnapshot, DurationNs, FrameId, HapticPulse,
    SessionId, TimestampNs, TrackingSnapshot,
};
use snail_protocol::{
    accepts_negotiated_version, capability_negotiated, current_version, decode_message,
    encode_message, interleaved_fec_negotiated, message_permitted, next_older_proposal,
    AudioCodecId, AudioDirection, AudioPacket, CapabilityFlags, ClientHello, ClientTelemetry,
    ClockSyncComplete, ClockSyncRequest, CodecId, CodecSet, ControllerState, Disconnect,
    DisconnectReason, EndpointCapabilities, Envelope, FrameFlags, Heartbeat, KeyframeReason,
    KeyframeRequest, Message, ProtocolVersion, Sequence, SettingId, SettingValue, SettingsQuery,
    SettingsUpdate, StreamReady, StreamStart, TelemetryQuantiles, TrackedPose, VideoFeedback,
    ViewLayout, WireList, DEFAULT_AUDIO_FRAME_SAMPLES, DEFAULT_AUDIO_SAMPLE_RATE_HZ,
    MAX_RELIABLE_MESSAGE_BYTES,
};
use snail_telemetry::{E2eLatencyHooks, E2eLatencySnapshot, LatencySummary};
use snail_timing::{
    ClockMapper, ClockSyncConfig, ClockSyncEstimator, ClockSyncSample, ObserveOutcome,
};

use crate::connection::{
    ConnectionIssue, ConnectionPhase, ConnectionStatusHandle, ServerTargetHandle,
};
use crate::desktop::{DesktopHandle, DesktopMonitor};
use crate::remote_settings::{Outgoing, RemoteSettingsHandle};
use crate::settings::ServerEndpoints;
use crate::video::{
    AssemblerConfig, AssemblyReport, CompleteSyntheticFrame, SyntheticAssembler,
    APPLICATION_DATAGRAM_BYTES,
};
use snail_transport::{
    Channel, ControlReceiveOutcome, ControlSendOutcome, RealtimePacket, ReceiveOutcome,
    SendOutcome, TcpControlStream, UdpTransport,
};

/// Largest reliable message of any version (a v0.7 settings snapshot does not
/// fit the older 512-byte payload bound).
const CONTROL_FRAME_LIMIT: usize = MAX_RELIABLE_MESSAGE_BYTES;
const DATAGRAM_LIMIT: usize = APPLICATION_DATAGRAM_BYTES;
const MAX_DATAGRAMS_PER_TICK: usize = 256;
const MAX_PENDING_HAPTICS: usize = 16;
const RECOVERY_REQUEST_RETRY_INTERVAL: Duration = Duration::from_millis(250);
pub(crate) const MAX_DEBUG_CONFIG_BYTES: u64 = 512;
const CLIENT_NAME: &str = "snail-quest";
/// Matches the PC PCVR receiver: mapping older than 30 s is rejected as stale.
const QUEST_MAPPING_MAX_AGE: DurationNs = DurationNs::new(30_000_000_000);

/// Explicit M6 debug endpoints and finite worker timing limits.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct NetworkWorkerConfig {
    pub avc_fixture_sink: bool,
    pub avc_native_sink: bool,
    /// Explicit controlled-PCVR profile; never inferred from image dimensions.
    pub pcvr_avc_sbs: bool,
    /// When true, uses Quest runtime OpenXR panel FOV instead of nominal CAL-5 +/-0.7 rad.
    pub headset_optics: bool,
    /// Initial headset display refresh rate in millihertz (`0` = default capability ceiling).
    pub headset_refresh_millihz: u32,
    /// Whether the OpenXR runtime supports `XR_KHR_android_surface_swapchain`
    /// for `DESKTOP_LAYER_V1`.
    pub desktop_layer_supported: bool,
    pub control_address: SocketAddr,
    pub realtime_address: SocketAddr,
    pub connect_timeout: Duration,
    pub handshake_timeout: Duration,
    pub reconnect_backoff: Duration,
    pub poll_interval: Duration,
    pub maximum_tracking_age: Duration,
    pub clock_sync_interval: Duration,
    pub clock_sync_timeout: Duration,
    pub heartbeat_interval: Duration,
    pub peer_timeout: Duration,
}

impl NetworkWorkerConfig {
    pub(crate) fn m6_debug(control_address: SocketAddr, realtime_address: SocketAddr) -> Self {
        Self {
            avc_fixture_sink: false,
            avc_native_sink: false,
            pcvr_avc_sbs: false,
            headset_optics: false,
            headset_refresh_millihz: 0,
            desktop_layer_supported: true,
            control_address,
            realtime_address,
            connect_timeout: Duration::from_millis(500),
            handshake_timeout: Duration::from_secs(2),
            reconnect_backoff: Duration::from_millis(250),
            poll_interval: Duration::from_millis(1),
            maximum_tracking_age: Duration::from_millis(25),
            clock_sync_interval: Duration::from_millis(250),
            clock_sync_timeout: Duration::from_millis(500),
            heartbeat_interval: Duration::from_secs(1),
            peer_timeout: Duration::from_secs(3),
        }
    }

    /// Checks everything but the endpoints, which a worker spawned with a
    /// [`ServerTargetHandle`] takes from the target instead.
    fn validate_profile(self) -> Result<Self, NetworkWorkerError> {
        if (self.avc_native_sink && !self.avc_fixture_sink)
            || (self.pcvr_avc_sbs && !self.avc_native_sink)
        {
            return Err(NetworkWorkerError::InvalidConfiguration(
                "native AVC profile",
            ));
        }
        for (name, value) in [
            ("connect_timeout", self.connect_timeout),
            ("handshake_timeout", self.handshake_timeout),
            ("reconnect_backoff", self.reconnect_backoff),
            ("poll_interval", self.poll_interval),
            ("maximum_tracking_age", self.maximum_tracking_age),
            ("clock_sync_interval", self.clock_sync_interval),
            ("clock_sync_timeout", self.clock_sync_timeout),
            ("heartbeat_interval", self.heartbeat_interval),
            ("peer_timeout", self.peer_timeout),
        ] {
            if value.is_zero() {
                return Err(NetworkWorkerError::InvalidConfiguration(name));
            }
        }
        duration_ns(self.maximum_tracking_age)?;
        Ok(self)
    }

    fn validate(self) -> Result<Self, NetworkWorkerError> {
        let config = self.validate_profile()?;
        if self.control_address.ip().is_unspecified()
            || self.realtime_address.ip().is_unspecified()
            || self.control_address.port() == 0
            || self.realtime_address.port() == 0
        {
            return Err(NetworkWorkerError::InvalidConfiguration("debug_endpoint"));
        }
        Ok(config)
    }

    /// The configured endpoints, as the initial target.
    fn endpoints(self) -> ServerEndpoints {
        ServerEndpoints {
            control: self.control_address,
            realtime: self.realtime_address,
        }
    }

    /// This configuration aimed at `endpoints`.
    fn aimed_at(self, endpoints: ServerEndpoints) -> Self {
        Self {
            control_address: endpoints.control,
            realtime_address: endpoints.realtime,
            ..self
        }
    }

    #[cfg(test)]
    pub(crate) const fn avc_dimensions(self) -> (u32, u32) {
        if self.pcvr_avc_sbs {
            (640, 360)
        } else {
            (320, 180)
        }
    }

    fn accepts_video(
        self,
        configuration: snail_protocol::StreamProtocolConfiguration,
        content: snail_protocol::StreamContent,
    ) -> bool {
        let codec_ok = if self.pcvr_avc_sbs || self.avc_native_sink {
            configuration.codec == CodecId::AVC || configuration.codec == CodecId::HEVC
        } else if self.avc_fixture_sink {
            configuration.codec == CodecId::AVC
        } else {
            configuration.codec == CodecId::SYNTHETIC_LAB
        };
        // Desktop content (UX-11) is one mono view; VR content is stereo.
        let desktop = !matches!(content, snail_protocol::StreamContent::Immersive);
        let layout = if self.pcvr_avc_sbs && !desktop {
            ViewLayout::StereoSideBySide
        } else {
            ViewLayout::Mono
        };
        if desktop && !self.pcvr_avc_sbs {
            return false;
        }
        if !codec_ok
            || configuration.view_layout != layout
            || !capabilities_for(self).supports(configuration)
        {
            return false;
        }
        let width = configuration.stream.width_pixels();
        let height = configuration.stream.height_pixels();
        if self.avc_native_sink {
            crate::image_layout::supported_native_extent(width, height)
        } else if self.avc_fixture_sink {
            (width, height, configuration.stream.refresh_rate_millihz()) == (320, 180, 30_000)
        } else {
            true
        }
    }
}

/// Fixed counters retained by the one-slot OpenXR-to-worker handoff.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct HandoffReport {
    pub published: u64,
    pub replaced: u64,
    pub contention_drops: u64,
    pub taken: u64,
}

#[derive(Debug)]
struct HandoffCounters {
    published: AtomicU64,
    replaced: AtomicU64,
    contention_drops: AtomicU64,
    taken: AtomicU64,
}

impl HandoffCounters {
    const fn new() -> Self {
        Self {
            published: AtomicU64::new(0),
            replaced: AtomicU64::new(0),
            contention_drops: AtomicU64::new(0),
            taken: AtomicU64::new(0),
        }
    }

    fn snapshot(&self) -> HandoffReport {
        HandoffReport {
            published: self.published.load(Ordering::Relaxed),
            replaced: self.replaced.load(Ordering::Relaxed),
            contention_drops: self.contention_drops.load(Ordering::Relaxed),
            taken: self.taken.load(Ordering::Relaxed),
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct QueuedTracking {
    snapshot: TrackingSnapshot,
    inputs: [Option<ControllerInputSnapshot>; 2],
}

/// Nonblocking bounded queue passing PC-sent haptics from network worker to Quest OpenXR thread.
#[derive(Clone, Default)]
pub(crate) struct HapticHandoff {
    queue: Arc<Mutex<VecDeque<HapticPulse>>>,
}

impl HapticHandoff {
    pub(crate) fn try_push(&self, pulse: HapticPulse) -> bool {
        let Ok(mut guard) = self.queue.try_lock() else {
            return false;
        };
        if guard.len() >= MAX_PENDING_HAPTICS {
            let _ = guard.pop_front();
        }
        guard.push_back(pulse);
        true
    }

    pub(crate) fn try_pop(&self) -> Option<HapticPulse> {
        self.queue.try_lock().ok().and_then(|mut q| q.pop_front())
    }

    pub(crate) fn clear(&self) {
        if let Ok(mut guard) = self.queue.try_lock() {
            guard.clear();
        }
    }
}

#[derive(Debug)]
struct HandoffShared {
    slot: Mutex<Option<QueuedTracking>>,
    wake: Condvar,
    stop_wake: Condvar,
    stop: AtomicBool,
    counters: HandoffCounters,
}

/// Cloneable publisher used only for nonblocking OpenXR-thread admission.
#[derive(Clone, Debug)]
pub(crate) struct TrackingHandoff {
    shared: Arc<HandoffShared>,
}

/// Result of one nonblocking publication attempt.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum HandoffPublication {
    Published,
    Replaced,
    DroppedContention,
}

/// Result of one nonblocking video publication attempt.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum VideoPublishOutcome {
    Published,
    Replaced,
    DependentDroppedBehindKeyframe,
    DroppedContention,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct VideoHandoffReport {
    pub published: u64,
    pub replaced: u64,
    pub dependent_dropped_behind_keyframe: u64,
    pub contention_drops: u64,
    pub taken: u64,
    pub generation_clears: u64,
    pub decoder_recovery_requests: u64,
    pub retained: bool,
    pub latest_frame_id: Option<u64>,
    pub presentation_selected: u64,
    pub presentation_late_drops: u64,
    pub presentation_contention: u64,
    pub e2e_latency: E2eLatencySnapshot,
    pub clock_mapper_revisions: u64,
    pub clock_map_failures: u64,
}

#[derive(Clone, Copy, Debug)]
struct QuestClockMapping {
    session_id: SessionId,
    mapper: ClockMapper,
}

#[derive(Debug)]
struct VideoHandoffShared {
    slot: Mutex<Option<QueuedCompleteFrame>>,
    notify: Condvar,
    generation: AtomicU64,
    active: AtomicBool,
    /// Packed `(width << 32) | height` (0 = unset) so geometry changes atomically without torn reads.
    negotiated_geometry: AtomicU64,
    /// `0` = AVC, `1` = HEVC.
    negotiated_codec: AtomicU8,
    published: AtomicU64,
    replaced: AtomicU64,
    dependent_dropped_behind_keyframe: AtomicU64,
    contention_drops: AtomicU64,
    taken: AtomicU64,
    generation_clears: AtomicU64,
    decoder_recovery_requests: AtomicU64,
    decoder_recovery_pending: AtomicU64,
    decoder_flush_epoch: AtomicU64,
    presentation_selected: AtomicU64,
    presentation_late_drops: AtomicU64,
    presentation_contention: AtomicU64,
    latency: Mutex<E2eLatencyHooks>,
    clock_mapping: Mutex<Option<QuestClockMapping>>,
    clock_mapper_revisions: AtomicU64,
    clock_map_failures: AtomicU64,
    /// Desktop source of the current stream; 0 for immersive content.
    desktop_source: AtomicU32,
    /// Active headset display refresh rate in millihertz (`0` = unset / use default).
    headset_refresh_millihz: AtomicU32,
    /// Motion fields that accompany the frames (SSW, RFC-0007).
    ssw: crate::ssw::SswLink,
}

#[derive(Debug)]
struct QueuedCompleteFrame {
    generation: u64,
    frame: CompleteSyntheticFrame,
}

/// Single complete-frame slot. Network publication and presentation
/// consumption are both nonblocking.
#[derive(Clone, Debug)]
pub(crate) struct VideoHandoff {
    shared: Arc<VideoHandoffShared>,
}

impl VideoHandoff {
    /// The motion fields of this stream's frames (SSW plan PR-7). They are
    /// side data of the video frames, so they travel with the video handoff.
    pub(crate) fn ssw(&self) -> &crate::ssw::SswLink {
        &self.shared.ssw
    }

    fn new() -> Self {
        Self {
            shared: Arc::new(VideoHandoffShared {
                slot: Mutex::new(None),
                notify: Condvar::new(),
                generation: AtomicU64::new(1),
                active: AtomicBool::new(false),
                negotiated_geometry: AtomicU64::new(0),
                negotiated_codec: AtomicU8::new(0),
                published: AtomicU64::new(0),
                replaced: AtomicU64::new(0),
                dependent_dropped_behind_keyframe: AtomicU64::new(0),
                contention_drops: AtomicU64::new(0),
                taken: AtomicU64::new(0),
                generation_clears: AtomicU64::new(0),
                decoder_recovery_requests: AtomicU64::new(0),
                decoder_recovery_pending: AtomicU64::new(0),
                decoder_flush_epoch: AtomicU64::new(0),
                presentation_selected: AtomicU64::new(0),
                presentation_late_drops: AtomicU64::new(0),
                presentation_contention: AtomicU64::new(0),
                latency: Mutex::new(E2eLatencyHooks::default()),
                clock_mapping: Mutex::new(None),
                clock_mapper_revisions: AtomicU64::new(0),
                clock_map_failures: AtomicU64::new(0),
                desktop_source: AtomicU32::new(0),
                headset_refresh_millihz: AtomicU32::new(0),
                ssw: crate::ssw::SswLink::default(),
            }),
        }
    }

    /// Records the observed headset display refresh rate in millihertz (`FX-4`).
    pub(crate) fn set_headset_refresh_millihz(&self, millihz: u32) {
        if (45_000..=144_000).contains(&millihz) {
            self.shared
                .headset_refresh_millihz
                .store(millihz, Ordering::Release);
        }
    }

    /// Observed headset display refresh rate in millihertz, or `0` if unset.
    pub(crate) fn headset_refresh_millihz(&self) -> u32 {
        self.shared.headset_refresh_millihz.load(Ordering::Acquire)
    }

    /// The stream shows desktop `source` (UX-11), or immersive content.
    pub(crate) fn set_desktop_source(&self, source: Option<u32>) {
        self.shared
            .desktop_source
            .store(source.unwrap_or(0), Ordering::Release);
    }

    /// Desktop source of the current stream; `None` while immersive.
    #[cfg_attr(not(target_os = "android"), allow(dead_code))]
    pub(crate) fn desktop_source(&self) -> Option<u32> {
        Some(self.shared.desktop_source.load(Ordering::Acquire)).filter(|source| *source != 0)
    }

    pub(crate) fn set_negotiated_geometry(&self, width: u32, height: u32) {
        let packed = (u64::from(width) << 32) | u64::from(height);
        self.shared
            .negotiated_geometry
            .store(packed, Ordering::Release);
    }

    pub(crate) fn set_negotiated_stream(&self, width: u32, height: u32, codec: CodecId) {
        self.set_negotiated_geometry(width, height);
        let encoded = u8::from(codec == CodecId::HEVC);
        self.shared
            .negotiated_codec
            .store(encoded, Ordering::Release);
    }

    fn clear_negotiated_geometry(&self) {
        self.shared.negotiated_geometry.store(0, Ordering::Release);
        self.shared.negotiated_codec.store(0, Ordering::Release);
    }

    #[cfg(any(test, target_os = "android"))]
    pub(crate) fn negotiated_codec(&self) -> snail_codec::VideoCodec {
        if self.shared.negotiated_codec.load(Ordering::Acquire) == 1 {
            snail_codec::VideoCodec::Hevc
        } else {
            snail_codec::VideoCodec::Avc
        }
    }

    #[cfg(any(test, target_os = "android"))]
    pub(crate) fn negotiated_geometry(&self) -> Option<(u32, u32)> {
        let packed = self.shared.negotiated_geometry.load(Ordering::Acquire);
        if packed == 0 {
            return None;
        }
        let width = (packed >> 32) as u32;
        let height = (packed & 0xffff_ffff) as u32;
        if width == 0 || height == 0 {
            None
        } else {
            Some((width, height))
        }
    }

    pub(crate) fn publish_clock_mapper(&self, session_id: SessionId, mapper: ClockMapper) {
        if let Ok(mut slot) = self.shared.clock_mapping.lock() {
            *slot = Some(QuestClockMapping { session_id, mapper });
            self.shared
                .clock_mapper_revisions
                .store(mapper.revision(), Ordering::Release);
        }
    }

    pub(crate) fn clear_clock_mapper(&self) {
        if let Ok(mut slot) = self.shared.clock_mapping.lock() {
            *slot = None;
        }
        self.shared
            .clock_mapper_revisions
            .store(0, Ordering::Release);
    }

    pub(crate) fn observe_present_timing(
        &self,
        present_now: TimestampNs,
        render_pose_time: TimestampNs,
        source_time: TimestampNs,
    ) {
        let mapped_source = if source_time.domain() == ClockDomain::Pc {
            self.shared.clock_mapping.try_lock().ok().and_then(|slot| {
                slot.as_ref().and_then(|mapping| {
                    match mapping
                        .mapper
                        .pc_to_headset(mapping.session_id, source_time, present_now)
                    {
                        Ok(mapped) => Some(mapped),
                        Err(_) => {
                            self.shared
                                .clock_map_failures
                                .fetch_add(1, Ordering::Relaxed);
                            None
                        }
                    }
                })
            })
        } else {
            None
        };
        if let Ok(mut latency) = self.shared.latency.try_lock() {
            let _ = latency.observe_pose_age_at_present(present_now, render_pose_time);
            if let Some(mapped) = mapped_source {
                let _ = latency.observe_source_mapped_to_present(present_now, mapped);
            }
        }
    }

    pub(crate) fn observe_quest_reassembly_ns(&self, reassembly_ns: i64) {
        if let Ok(mut latency) = self.shared.latency.try_lock() {
            latency.observe_quest_reassembly(reassembly_ns);
        }
    }

    #[cfg_attr(not(target_os = "android"), allow(dead_code))]
    pub(crate) fn observe_quest_decode_ns(&self, decode_ns: i64) {
        if let Ok(mut latency) = self.shared.latency.try_lock() {
            latency.observe_quest_decode(decode_ns);
        }
    }

    #[cfg_attr(not(target_os = "android"), allow(dead_code))]
    pub(crate) fn observe_quest_ahb_convert_ns(&self, ahb_ns: i64) {
        if let Ok(mut latency) = self.shared.latency.try_lock() {
            latency.observe_quest_ahb_convert(ahb_ns);
        }
    }

    pub(crate) fn observe_lan_source_to_receive_hs(
        &self,
        receive_time: TimestampNs,
        source_time: TimestampNs,
    ) {
        if source_time.domain() != ClockDomain::Pc {
            return;
        }
        let mapped_source = self.shared.clock_mapping.try_lock().ok().and_then(|slot| {
            slot.as_ref().and_then(|mapping| {
                mapping
                    .mapper
                    .pc_to_headset(mapping.session_id, source_time, receive_time)
                    .ok()
            })
        });
        if let Some(mapped) = mapped_source {
            if let Ok(mut latency) = self.shared.latency.try_lock() {
                let _ = latency.observe_headset_lan_source_to_receive(receive_time, mapped);
            }
        }
    }

    pub(crate) fn telemetry_snapshot(&self) -> (E2eLatencySnapshot, u64) {
        let snap = self
            .shared
            .latency
            .try_lock()
            .map(|latency| latency.snapshot())
            .unwrap_or_default();
        let drops = self.shared.presentation_late_drops.load(Ordering::Relaxed);
        (snap, drops)
    }

    fn try_publish(&self, frame: CompleteSyntheticFrame) -> VideoPublishOutcome {
        match self.shared.slot.try_lock() {
            Ok(mut slot) => {
                let generation = self.shared.generation.load(Ordering::Acquire);
                let incoming_keyframe = frame.metadata.flags.contains(FrameFlags::KEYFRAME);
                if slot.as_ref().is_some_and(|existing| {
                    existing.generation == generation
                        && existing.frame.metadata.flags.contains(FrameFlags::KEYFRAME)
                }) && !incoming_keyframe
                {
                    // FX-2: never let a dependent P-frame overwrite an unread
                    // keyframe waiting for the decoder thread.
                    self.shared
                        .dependent_dropped_behind_keyframe
                        .fetch_add(1, Ordering::Relaxed);
                    return VideoPublishOutcome::DependentDroppedBehindKeyframe;
                }
                let replaced = slot
                    .replace(QueuedCompleteFrame { generation, frame })
                    .is_some_and(|existing| existing.generation == generation);
                if replaced {
                    self.shared.replaced.fetch_add(1, Ordering::Relaxed);
                }
                self.shared.published.fetch_add(1, Ordering::Relaxed);
                self.shared.notify.notify_all();
                if replaced {
                    VideoPublishOutcome::Replaced
                } else {
                    VideoPublishOutcome::Published
                }
            }
            Err(TryLockError::WouldBlock | TryLockError::Poisoned(_)) => {
                self.shared.contention_drops.fetch_add(1, Ordering::Relaxed);
                VideoPublishOutcome::DroppedContention
            }
        }
    }

    /// Signals the network worker that the decoder sink broke reference chain
    /// or hit its watchdog and requires a fresh IDR from the server.
    #[cfg_attr(not(any(test, target_os = "android")), allow(dead_code))]
    pub(crate) fn request_decoder_recovery(&self) {
        self.shared
            .decoder_recovery_requests
            .fetch_add(1, Ordering::Relaxed);
        self.shared
            .decoder_recovery_pending
            .fetch_add(1, Ordering::Release);
    }

    fn take_decoder_recovery_requests(&self) -> u64 {
        self.shared
            .decoder_recovery_pending
            .swap(0, Ordering::AcqRel)
    }

    /// Requests an in-band MediaCodec flush without incrementing the visible
    /// stream generation (preserving the last rendered frame while awaiting an IDR).
    pub(crate) fn request_decoder_flush(&self) {
        self.shared
            .decoder_flush_epoch
            .fetch_add(1, Ordering::AcqRel);
        if let Ok(mut slot) = self.shared.slot.try_lock() {
            if slot
                .as_ref()
                .is_some_and(|queued| !queued.frame.metadata.flags.contains(FrameFlags::KEYFRAME))
            {
                *slot = None;
            }
        }
        self.shared.notify.notify_all();
    }

    #[cfg(any(test, target_os = "android"))]
    pub(crate) fn decoder_flush_epoch(&self) -> u64 {
        self.shared.decoder_flush_epoch.load(Ordering::Acquire)
    }

    #[cfg(any(test, target_os = "android"))]
    pub(crate) fn has_pending_keyframe(&self) -> bool {
        let generation = self.shared.generation.load(Ordering::Acquire);
        self.shared.slot.try_lock().is_ok_and(|slot| {
            slot.as_ref().is_some_and(|queued| {
                queued.generation == generation
                    && queued.frame.metadata.flags.contains(FrameFlags::KEYFRAME)
            })
        })
    }

    #[cfg_attr(not(target_os = "android"), allow(dead_code))]
    pub(crate) fn notify_waiters(&self) {
        self.shared.notify.notify_all();
    }

    #[cfg_attr(not(target_os = "android"), allow(dead_code))]
    pub(crate) fn wait_for_publish(&self, timeout: Duration, stop: &AtomicBool) {
        if stop.load(Ordering::Acquire) {
            return;
        }
        let Ok(guard) = self.shared.slot.lock() else {
            return;
        };
        let generation = self.shared.generation.load(Ordering::Acquire);
        if guard
            .as_ref()
            .is_some_and(|queued| queued.generation == generation)
        {
            return;
        }
        let _ = self.shared.notify.wait_timeout(guard, timeout);
    }

    #[cfg(any(test, target_os = "android"))]
    pub(crate) fn try_take(&self) -> Option<CompleteSyntheticFrame> {
        let mut slot = match self.shared.slot.try_lock() {
            Ok(slot) => slot,
            Err(TryLockError::WouldBlock | TryLockError::Poisoned(_)) => return None,
        };
        let current_generation = self.shared.generation.load(Ordering::Acquire);
        let frame = slot
            .take()
            .filter(|queued| queued.generation == current_generation)
            .map(|queued| queued.frame);
        if frame.is_some() {
            self.shared.taken.fetch_add(1, Ordering::Relaxed);
        }
        frame
    }

    fn begin_generation(&self) {
        self.invalidate_generation();
        self.shared.active.store(true, Ordering::Release);
    }

    #[cfg(target_os = "android")]
    pub(crate) fn decoder_generation(&self) -> (u64, bool) {
        (
            self.shared.generation.load(Ordering::Acquire),
            self.shared.active.load(Ordering::Acquire),
        )
    }

    fn end_generation(&self) {
        self.shared.active.store(false, Ordering::Release);
        self.clear_negotiated_geometry();
        self.invalidate_generation();
    }

    fn invalidate_generation(&self) {
        self.shared.generation.fetch_add(1, Ordering::AcqRel);
        if let Ok(mut slot) = self.shared.slot.try_lock() {
            *slot = None;
        }
        self.shared
            .generation_clears
            .fetch_add(1, Ordering::Relaxed);
        self.shared.notify.notify_all();
    }

    pub(crate) fn select_for_presentation(&self, now: TimestampNs) -> VideoPresentationSelection {
        if !self.shared.active.load(Ordering::Acquire) {
            return VideoPresentationSelection::Local;
        }
        let mut slot = match self.shared.slot.try_lock() {
            Ok(slot) => slot,
            Err(TryLockError::WouldBlock | TryLockError::Poisoned(_)) => {
                self.shared
                    .presentation_contention
                    .fetch_add(1, Ordering::Relaxed);
                return VideoPresentationSelection::ReuseRemote;
            }
        };
        let current_generation = self.shared.generation.load(Ordering::Acquire);
        let Some(queued) = slot.take() else {
            return VideoPresentationSelection::ReuseRemote;
        };
        if queued.generation != current_generation {
            return VideoPresentationSelection::ReuseRemote;
        }
        self.shared.taken.fetch_add(1, Ordering::Relaxed);
        if now.domain() != ClockDomain::Headset || now > queued.frame.metadata.target_display_time {
            self.shared
                .presentation_late_drops
                .fetch_add(1, Ordering::Relaxed);
            return VideoPresentationSelection::ReuseRemote;
        }
        self.shared
            .presentation_selected
            .fetch_add(1, Ordering::Relaxed);
        self.observe_present_timing(
            now,
            queued.frame.metadata.render_pose_time,
            queued.frame.metadata.source_time,
        );
        VideoPresentationSelection::Remote {
            frame_id: queued.frame.metadata.frame_id,
            source_time: queued.frame.metadata.source_time,
        }
    }

    #[cfg_attr(not(any(target_os = "android", test)), allow(dead_code))]
    pub(crate) fn report(&self) -> VideoHandoffReport {
        let current_generation = self.shared.generation.load(Ordering::Acquire);
        let (retained, latest_frame_id) =
            self.shared
                .slot
                .try_lock()
                .map_or((false, None), |slot| match slot.as_ref() {
                    Some(queued) if queued.generation == current_generation => {
                        (true, Some(queued.frame.metadata.frame_id.get()))
                    }
                    Some(_) | None => (false, None),
                });
        let e2e_latency = self
            .shared
            .latency
            .try_lock()
            .map(|latency| latency.snapshot())
            .unwrap_or_default();
        VideoHandoffReport {
            published: self.shared.published.load(Ordering::Relaxed),
            replaced: self.shared.replaced.load(Ordering::Relaxed),
            dependent_dropped_behind_keyframe: self
                .shared
                .dependent_dropped_behind_keyframe
                .load(Ordering::Relaxed),
            contention_drops: self.shared.contention_drops.load(Ordering::Relaxed),
            taken: self.shared.taken.load(Ordering::Relaxed),
            generation_clears: self.shared.generation_clears.load(Ordering::Relaxed),
            decoder_recovery_requests: self
                .shared
                .decoder_recovery_requests
                .load(Ordering::Relaxed),
            retained,
            latest_frame_id,
            presentation_selected: self.shared.presentation_selected.load(Ordering::Relaxed),
            presentation_late_drops: self.shared.presentation_late_drops.load(Ordering::Relaxed),
            presentation_contention: self.shared.presentation_contention.load(Ordering::Relaxed),
            e2e_latency,
            clock_mapper_revisions: self.shared.clock_mapper_revisions.load(Ordering::Relaxed),
            clock_map_failures: self.shared.clock_map_failures.load(Ordering::Relaxed),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum VideoPresentationSelection {
    Remote {
        frame_id: snail_core::FrameId,
        source_time: TimestampNs,
    },
    ReuseRemote,
    Local,
}

impl TrackingHandoff {
    fn new() -> Self {
        Self {
            shared: Arc::new(HandoffShared {
                slot: Mutex::new(None),
                wake: Condvar::new(),
                stop_wake: Condvar::new(),
                stop: AtomicBool::new(false),
                counters: HandoffCounters::new(),
            }),
        }
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn try_publish(&self, snapshot: TrackingSnapshot) -> HandoffPublication {
        self.try_publish_with_controls(snapshot, [None, None])
    }

    pub(crate) fn try_publish_with_controls(
        &self,
        snapshot: TrackingSnapshot,
        inputs: [Option<ControllerInputSnapshot>; 2],
    ) -> HandoffPublication {
        match self.shared.slot.try_lock() {
            Ok(mut slot) => {
                let replaced = slot.replace(QueuedTracking { snapshot, inputs }).is_some();
                self.shared
                    .counters
                    .published
                    .fetch_add(1, Ordering::Relaxed);
                if replaced {
                    self.shared
                        .counters
                        .replaced
                        .fetch_add(1, Ordering::Relaxed);
                }
                drop(slot);
                self.shared.wake.notify_one();
                if replaced {
                    HandoffPublication::Replaced
                } else {
                    HandoffPublication::Published
                }
            }
            Err(TryLockError::WouldBlock | TryLockError::Poisoned(_)) => {
                self.shared
                    .counters
                    .contention_drops
                    .fetch_add(1, Ordering::Relaxed);
                HandoffPublication::DroppedContention
            }
        }
    }

    #[cfg_attr(not(test), allow(dead_code))]
    fn take(&self) -> Option<TrackingSnapshot> {
        self.take_with_controls().map(|(snapshot, _)| snapshot)
    }

    fn take_with_controls(
        &self,
    ) -> Option<(TrackingSnapshot, [Option<ControllerInputSnapshot>; 2])> {
        let mut slot = self
            .shared
            .slot
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let value = slot.take().map(|queued| (queued.snapshot, queued.inputs));
        drop(slot);
        if value.is_some() {
            self.shared.counters.taken.fetch_add(1, Ordering::Relaxed);
        }
        value
    }

    fn wait(&self, timeout: Duration) {
        let slot = self
            .shared
            .slot
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if slot.is_none() && !self.should_stop() {
            let _ = self.shared.wake.wait_timeout(slot, timeout);
        }
    }

    fn wait_for_stop_or_timeout(&self, timeout: Duration) {
        let started = Instant::now();
        let mut slot = self
            .shared
            .slot
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        loop {
            if self.should_stop() {
                return;
            }
            let Some(remaining) = timeout.checked_sub(started.elapsed()) else {
                return;
            };
            if remaining.is_zero() {
                return;
            }
            let (guard, result) = self
                .shared
                .stop_wake
                .wait_timeout(slot, remaining)
                .unwrap_or_else(|error| error.into_inner());
            slot = guard;
            if result.timed_out() {
                return;
            }
        }
    }

    pub(crate) fn request_stop(&self) {
        self.shared.stop.store(true, Ordering::Release);
        self.shared.wake.notify_all();
        self.shared.stop_wake.notify_all();
    }

    fn should_stop(&self) -> bool {
        self.shared.stop.load(Ordering::Acquire)
    }

    pub(crate) fn report(&self) -> HandoffReport {
        self.shared.counters.snapshot()
    }
}

/// Bounded final report returned when the M6 network worker stops.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct NetworkWorkerReport {
    pub avc_decoder: Option<crate::decode_sink::SinkReport>,
    pub connection_attempts: u64,
    pub sessions_established: u64,
    pub reconnects: u64,
    pub handshake_failures: u64,
    /// Handshakes retried with an older proposal after an exact-version server closed.
    pub version_downgrades: u64,
    /// Minor selected by the server for the most recent session.
    pub negotiated_minor: Option<u16>,
    pub disconnects: u64,
    pub tracking_taken: u64,
    pub tracking_expired: u64,
    pub tracking_encoded: u64,
    pub tracking_sent: u64,
    pub tracking_would_block: u64,
    pub tracking_generation_changes: u64,
    pub heartbeats_sent: u64,
    pub clock_sync_requests_sent: u64,
    pub clock_sync_completions_sent: u64,
    pub clock_sync_timeouts: u64,
    pub clock_samples_accepted: u64,
    pub clock_outliers_rejected: u64,
    pub invalid_datagrams: u64,
    pub invalid_control_frames: u64,
    pub peer_timeouts: u64,
    pub handoff: HandoffReport,
    pub stream_starts: u64,
    pub stream_ready_sent: u64,
    pub duplicate_stream_starts: u64,
    pub stream_stops: u64,
    pub video_datagrams_received: u64,
    pub downlink_audio_packets_received: u64,
    /// Datagrams and complete frames of the native desktop layer stream.
    pub layer_datagrams_received: u64,
    pub layer_frames_completed: u64,
    pub uplink_mic_packets_sent: u64,
    pub keyframe_requests_sent: u64,
    pub keyframe_request_retries: u64,
    pub keyframe_requests_coalesced: u64,
    pub recovery_keyframes_completed: u64,
    pub video_feedbacks_sent: u64,
    pub client_telemetries_sent: u64,
    /// `MotionFieldChunk` datagrams accepted (SSW, `SSW_V1` sessions only).
    pub ssw_chunks_received: u64,
    /// `SswTelemetry` datagrams sent (1 Hz while streaming).
    pub ssw_telemetries_sent: u64,
    /// Request-to-assembled-IDR time: <50, 50–100, 100–250, >=250 ms.
    pub recovery_request_to_idr_buckets: [u64; 4],
    pub recovery_request_to_idr_max_ns: u64,
    pub dependent_frames_suppressed: u64,
    pub avc_frame_id_gap_events: u64,
    pub avc_missing_frame_ids: u64,
    pub video_assembly: AssemblyReport,
    pub video_handoff: VideoHandoffReport,
    pub shutdown_elapsed_ns: u64,
    /// Kernel-effective realtime socket tuning of the latest session.
    pub udp_socket_tuning: Option<snail_transport::AppliedSocketTuning>,
    pub terminal_error: Option<String>,
}

impl NetworkWorkerReport {
    fn record_session(&mut self) {
        if self.sessions_established != 0 {
            self.reconnects = self.reconnects.saturating_add(1);
        }
        self.sessions_established = self.sessions_established.saturating_add(1);
        self.terminal_error = None;
    }

    fn record_tracking_send(&mut self, outcome: SendOutcome) {
        match outcome {
            SendOutcome::Sent { .. } => {
                self.tracking_sent = self.tracking_sent.saturating_add(1);
            }
            SendOutcome::WouldBlock => {
                self.tracking_would_block = self.tracking_would_block.saturating_add(1);
            }
            SendOutcome::DroppedExpired => {
                self.tracking_expired = self.tracking_expired.saturating_add(1);
            }
        }
    }
}

/// Handle whose shutdown wait is explicitly bounded.
pub(crate) struct NetworkWorkerHandle {
    #[cfg(target_os = "android")]
    decoder: Option<crate::decode_sink::SinkHandle>,
    handoff: TrackingHandoff,
    video_handoff: VideoHandoff,
    #[cfg_attr(not(target_os = "android"), allow(dead_code))]
    haptic_handoff: HapticHandoff,
    connection: ConnectionStatusHandle,
    remote_settings: RemoteSettingsHandle,
    desktop: DesktopHandle,
    target: ServerTargetHandle,
    report_rx: mpsc::Receiver<NetworkWorkerReport>,
    join: Option<JoinHandle<()>>,
}

impl NetworkWorkerHandle {
    #[cfg(target_os = "android")]
    pub(crate) fn native_handoff(&self) -> Option<crate::native_handoff::Handoff> {
        self.decoder.as_ref().map(|d| d.native_handoff())
    }
    pub(crate) fn handoff(&self) -> TrackingHandoff {
        self.handoff.clone()
    }

    pub(crate) fn video_handoff(&self) -> VideoHandoff {
        self.video_handoff.clone()
    }

    /// Readable connection state for logs and the in-headset menu.
    pub(crate) fn connection_status(&self) -> ConnectionStatusHandle {
        self.connection.clone()
    }

    /// The PC the worker connects to; the menu changes it (UX-9).
    pub(crate) fn server_target(&self) -> ServerTargetHandle {
        self.target.clone()
    }

    /// The PC's settings and the way to change them (protocol v0.7).
    pub(crate) fn remote_settings(&self) -> RemoteSettingsHandle {
        self.remote_settings.clone()
    }

    /// The PC's monitors and which one is shown (UX-11).
    #[cfg_attr(not(target_os = "android"), allow(dead_code))]
    pub(crate) fn desktop(&self) -> DesktopHandle {
        self.desktop.clone()
    }

    #[cfg_attr(not(target_os = "android"), allow(dead_code))]
    pub(crate) fn haptic_handoff(&self) -> HapticHandoff {
        self.haptic_handoff.clone()
    }

    pub(crate) fn shutdown(
        mut self,
        timeout: Duration,
    ) -> Result<NetworkWorkerReport, NetworkWorkerError> {
        let shutdown_started = Instant::now();
        self.handoff.request_stop();
        #[cfg(target_os = "android")]
        if let Some(decoder) = &self.decoder {
            decoder.request_stop();
        }
        let mut report = self
            .report_rx
            .recv_timeout(timeout)
            .map_err(|_| NetworkWorkerError::ShutdownTimeout)?;
        if let Some(join) = self.join.take() {
            join.join()
                .map_err(|_| NetworkWorkerError::WorkerPanicked)?;
        }
        #[cfg(target_os = "android")]
        if let Some(decoder) = self.decoder.take() {
            report.avc_decoder = Some(
                decoder
                    .shutdown(
                        timeout
                            .checked_sub(shutdown_started.elapsed())
                            .ok_or(NetworkWorkerError::ShutdownTimeout)?,
                    )
                    .map_err(NetworkWorkerError::Decoder)?,
            );
        }
        report.shutdown_elapsed_ns = elapsed_ns(shutdown_started);
        Ok(report)
    }
}

impl Drop for NetworkWorkerHandle {
    fn drop(&mut self) {
        self.handoff.request_stop();
    }
}

/// Creates exactly one worker aimed at the configured endpoints.
#[cfg_attr(not(test), allow(dead_code))] // The app uses a target (UX-9).
pub(crate) fn spawn_network_worker<F>(
    config: NetworkWorkerConfig,
    clock: F,
) -> Result<NetworkWorkerHandle, NetworkWorkerError>
where
    F: Fn() -> Result<TimestampNs, String> + Send + Sync + 'static,
{
    let config = config.validate()?;
    let target = ServerTargetHandle::new(Some(config.endpoints()));
    spawn_network_worker_with_target(config, target, clock)
}

/// Creates exactly one worker and its one-slot publisher. The worker connects
/// to whatever `target` holds (and stays idle while it holds nothing); the
/// endpoints inside `config` are ignored.
pub(crate) fn spawn_network_worker_with_target<F>(
    config: NetworkWorkerConfig,
    target: ServerTargetHandle,
    clock: F,
) -> Result<NetworkWorkerHandle, NetworkWorkerError>
where
    F: Fn() -> Result<TimestampNs, String> + Send + Sync + 'static,
{
    let config = config.validate_profile()?;
    let handoff = TrackingHandoff::new();
    let video_handoff = VideoHandoff::new();
    if config.headset_refresh_millihz != 0 {
        video_handoff.set_headset_refresh_millihz(config.headset_refresh_millihz);
    }
    let haptic_handoff = HapticHandoff::default();
    #[cfg(target_os = "android")]
    let decoder = if config.avc_fixture_sink {
        Some(
            crate::decode_sink::spawn(
                video_handoff.clone(),
                handoff.clone(),
                config.avc_native_sink,
                config.pcvr_avc_sbs,
            )
            .map_err(NetworkWorkerError::Decoder)?,
        )
    } else {
        None
    };
    let worker_handoff = handoff.clone();
    let worker_video_handoff = video_handoff.clone();
    let worker_haptic_handoff = haptic_handoff.clone();
    let connection = ConnectionStatusHandle::new(target.get().1.map(|endpoints| endpoints.control));
    let worker_connection = connection.clone();
    let worker_target = target.clone();
    let remote_settings = RemoteSettingsHandle::default();
    let worker_remote_settings = remote_settings.clone();
    let desktop = DesktopHandle::default();
    let worker_desktop = desktop.clone();
    let (report_tx, report_rx) = mpsc::sync_channel(1);
    let join = thread::Builder::new()
        .name("snailxr-m6-network".to_owned())
        .spawn(move || {
            let report = run_worker(
                config,
                &worker_handoff,
                &worker_video_handoff,
                &worker_haptic_handoff,
                &worker_connection,
                &worker_remote_settings,
                &worker_desktop,
                &worker_target,
                &clock,
            );
            let _ = report_tx.send(report);
        })
        .map_err(NetworkWorkerError::Spawn)?;
    Ok(NetworkWorkerHandle {
        #[cfg(target_os = "android")]
        decoder,
        handoff,
        video_handoff,
        haptic_handoff,
        connection,
        remote_settings,
        desktop,
        target,
        report_rx,
        join: Some(join),
    })
}

#[allow(clippy::too_many_arguments)]
fn run_worker<F>(
    config: NetworkWorkerConfig,
    handoff: &TrackingHandoff,
    video_handoff: &VideoHandoff,
    haptic_handoff: &HapticHandoff,
    connection: &ConnectionStatusHandle,
    remote_settings: &RemoteSettingsHandle,
    desktop: &DesktopHandle,
    target: &ServerTargetHandle,
    clock: &F,
) -> NetworkWorkerReport
where
    F: Fn() -> Result<TimestampNs, String>,
{
    let mut report = NetworkWorkerReport::default();
    let mut proposal = current_version();
    let mut aimed_revision = None;
    while !handoff.should_stop() {
        let (target_revision, endpoints) = target.get();
        if aimed_revision != Some(target_revision) {
            // A new PC: forget the old one's protocol and failure.
            aimed_revision = Some(target_revision);
            proposal = current_version();
            connection.update(|status| {
                status.server = endpoints.map(|endpoints| endpoints.control);
                status.negotiated = None;
                status.compatibility_mode = false;
                status.issue = None;
            });
        }
        let Some(endpoints) = endpoints else {
            connection.update(|status| status.phase = ConnectionPhase::Idle);
            handoff.wait_for_stop_or_timeout(config.reconnect_backoff);
            continue;
        };
        let config = config.aimed_at(endpoints);
        report.connection_attempts = report.connection_attempts.saturating_add(1);
        let attempt = report.connection_attempts;
        connection.update(|status| {
            status.phase = ConnectionPhase::Connecting;
            status.attempt = attempt;
        });
        match connect_session(config, proposal, handoff, video_handoff, &mut report) {
            Ok(mut session) => {
                // A downgraded session re-probes the newest version next time so
                // an updated PC is used without restarting the app.
                proposal = current_version();
                report.record_session();
                connection.update(|status| {
                    status.phase = ConnectionPhase::SyncingClock;
                    status.negotiated = Some(session.version);
                    status.compatibility_mode = session.version.minor < current_version().minor;
                    status.issue = None;
                });
                let mut phases = SessionPhases::new(connection);
                remote_settings.begin_session(capability_negotiated(
                    session.version,
                    session.negotiated_features,
                    CapabilityFlags::SETTINGS_V1,
                ));
                remote_settings.begin_streamers(capability_negotiated(
                    session.version,
                    session.negotiated_features,
                    CapabilityFlags::STREAMERS_V1,
                ));
                remote_settings.begin_space_drag(capability_negotiated(
                    session.version,
                    session.negotiated_features,
                    CapabilityFlags::SPACE_DRAG_V1,
                ));
                desktop.begin_session(capability_negotiated(
                    session.version,
                    session.negotiated_features,
                    CapabilityFlags::DESKTOP_V1,
                ));
                desktop.set_pointer_available(capability_negotiated(
                    session.version,
                    session.negotiated_features,
                    CapabilityFlags::POINTER_V1,
                ));
                desktop.set_overlay_available(capability_negotiated(
                    session.version,
                    session.negotiated_features,
                    CapabilityFlags::DESKTOP_OVERLAY_V1,
                ));
                desktop.set_keyboard_available(capability_negotiated(
                    session.version,
                    session.negotiated_features,
                    CapabilityFlags::KEYBOARD_V1,
                ));
                video_handoff.ssw().begin_session(capability_negotiated(
                    session.version,
                    session.negotiated_features,
                    CapabilityFlags::SSW_V1,
                ));
                desktop.layer().begin_session(
                    capability_negotiated(
                        session.version,
                        session.negotiated_features,
                        CapabilityFlags::DESKTOP_LAYER_V1,
                    ) && session
                        .negotiated_features
                        .contains(CapabilityFlags::COMPACT_VIDEO_FEC),
                );
                let result = run_session(
                    config,
                    handoff,
                    video_handoff,
                    haptic_handoff,
                    remote_settings,
                    desktop,
                    target,
                    target_revision,
                    clock,
                    &mut session,
                    &mut report,
                    &mut phases,
                );
                remote_settings.end_session();
                video_handoff.ssw().end_session();
                desktop.layer().begin_session(false);
                desktop.end_session();
                video_handoff.set_desktop_source(None);
                match result {
                    Ok(()) => {}
                    Err(error) => {
                        report.disconnects = report.disconnects.saturating_add(1);
                        if matches!(error, NetworkWorkerError::PeerTimedOut) {
                            report.peer_timeouts = report.peer_timeouts.saturating_add(1);
                        }
                        connection.update(|status| {
                            status.phase = ConnectionPhase::Retrying;
                            status.issue = Some(ConnectionIssue::from_error(&error));
                        });
                        report.terminal_error = Some(error.to_string());
                    }
                }
                // All error exits invalidate media and clear session clock mapping.
                video_handoff.end_generation();
                video_handoff.clear_clock_mapper();
                haptic_handoff.clear();
            }
            Err(error) => {
                report.handshake_failures = report.handshake_failures.saturating_add(1);
                let mut issue = ConnectionIssue::from_error(&error);
                if matches!(error, NetworkWorkerError::HandshakeClosedByPeer) {
                    let rejected = proposal;
                    proposal = match next_older_proposal(proposal) {
                        Some(older) => {
                            report.version_downgrades = report.version_downgrades.saturating_add(1);
                            issue = ConnectionIssue::ServerRejectedVersion { proposed: rejected };
                            older
                        }
                        None => {
                            issue = ConnectionIssue::ServerProtocolUnsupported {
                                newest: current_version(),
                                oldest: rejected,
                            };
                            current_version()
                        }
                    };
                }
                if !matches!(error, NetworkWorkerError::Stopped) {
                    connection.update(|status| {
                        status.phase = ConnectionPhase::Retrying;
                        status.issue = Some(issue);
                    });
                }
                report.terminal_error = Some(error.to_string());
            }
        }
        if !handoff.should_stop() && target.revision() == target_revision {
            handoff.wait_for_stop_or_timeout(config.reconnect_backoff);
        }
    }
    connection.update(|status| status.phase = ConnectionPhase::Stopped);
    report.handoff = handoff.report();
    report.video_handoff = video_handoff.report();
    report
}

/// Publishes session phases on change only (one comparison per loop turn).
struct SessionPhases<'a> {
    connection: &'a ConnectionStatusHandle,
    published: ConnectionPhase,
    clock_samples_at_start: Option<u64>,
}

impl<'a> SessionPhases<'a> {
    fn new(connection: &'a ConnectionStatusHandle) -> Self {
        Self {
            connection,
            published: ConnectionPhase::SyncingClock,
            clock_samples_at_start: None,
        }
    }

    fn observe(&mut self, report: &NetworkWorkerReport, streaming: bool) {
        let at_start = *self
            .clock_samples_at_start
            .get_or_insert(report.clock_samples_accepted);
        let phase = if streaming {
            ConnectionPhase::Streaming
        } else if report.clock_samples_accepted > at_start {
            ConnectionPhase::WaitingForStream
        } else {
            ConnectionPhase::SyncingClock
        };
        if phase != self.published {
            self.published = phase;
            self.connection.update(|status| status.phase = phase);
        }
    }
}

struct NetworkSession {
    /// Protocol version selected by the server for this session (RFC-0006).
    version: ProtocolVersion,
    control: TcpControlStream,
    udp: UdpTransport,
    session_id: SessionId,
    negotiated_features: CapabilityFlags,
    negotiated_codecs: CodecSet,
}

#[derive(Clone, Copy, Debug, Default)]
struct VideoPacketTracker {
    highest_sequence: Option<Sequence>,
    expected_packets: u64,
    received_packets: u64,
    unique_packets: u64,
    duplicate_packets: u32,
    reordered_packets: u32,
    maximum_sequence_gap: u32,
}

impl VideoPacketTracker {
    fn record_packet(&mut self, seq: Sequence, is_duplicate: bool) {
        self.received_packets = self.received_packets.saturating_add(1);
        if is_duplicate {
            self.duplicate_packets = self.duplicate_packets.saturating_add(1);
            return;
        }
        match self.highest_sequence {
            None => {
                self.highest_sequence = Some(seq);
                self.expected_packets = 1;
                self.unique_packets = 1;
            }
            Some(highest) if seq.is_newer_than(highest) => {
                let gap = seq.get().wrapping_sub(highest.get());
                if gap > 1 {
                    self.maximum_sequence_gap = self.maximum_sequence_gap.max(gap - 1);
                }
                self.expected_packets = self.expected_packets.saturating_add(u64::from(gap));
                self.unique_packets = self.unique_packets.saturating_add(1);
                self.highest_sequence = Some(seq);
            }
            Some(_) => {
                self.reordered_packets = self.reordered_packets.saturating_add(1);
                if self.unique_packets < self.expected_packets {
                    self.unique_packets = self.unique_packets.saturating_add(1);
                }
            }
        }
    }

    fn shortfall(&self) -> u64 {
        self.expected_packets.saturating_sub(self.unique_packets)
    }
}

fn quantiles_from_summary(s: Option<LatencySummary>) -> TelemetryQuantiles {
    match s {
        Some(v) => TelemetryQuantiles {
            total_observations: v.total_observations,
            retained_observations: v.retained_observations,
            minimum_ns: v.minimum_ns,
            p50_ns: v.p50_ns,
            p95_ns: v.p95_ns,
            maximum_ns: v.maximum_ns,
        },
        None => TelemetryQuantiles::default(),
    }
}

#[derive(Debug)]
struct ActiveSyntheticStream {
    start: StreamStart,
    assembler: SyntheticAssembler,
    recovery_outstanding: bool,
    recovery_requested_at: Option<Instant>,
    recovery_first_requested_at: Option<Instant>,
    last_good_frame: FrameId,
    awaiting_independent_frame: bool,
    next_recovery_sequence: Sequence,
    packet_tracker: VideoPacketTracker,
    next_feedback_sequence: Sequence,
    next_telemetry_sequence: Sequence,
}

/// The native desktop layer stream of the session (`DESKTOP_LAYER_V1`).
struct ActiveLayer {
    stream: crate::desktop_layer::LayerStream,
    assembler: SyntheticAssembler,
    last_good_frame: FrameId,
    next_keyframe_sequence: Sequence,
    last_keyframe_request: Option<Instant>,
    /// Frames were lost since the last keyframe request.
    loss_pending: bool,
}

/// Shortest gap between two layer keyframe requests.
const LAYER_KEYFRAME_REQUEST_INTERVAL: Duration = Duration::from_millis(150);

#[derive(Clone, Copy, Debug)]
enum SessionControl {
    StreamStart(StreamStart),
    StreamStop(snail_protocol::StreamStop),
    Invalid,
}

fn connect_session(
    config: NetworkWorkerConfig,
    proposed: ProtocolVersion,
    handoff: &TrackingHandoff,
    video_handoff: &VideoHandoff,
    report: &mut NetworkWorkerReport,
) -> Result<NetworkSession, NetworkWorkerError> {
    let client_caps = capabilities_for_refresh(config, video_handoff.headset_refresh_millihz());
    let mut control = TcpControlStream::connect_timeout(
        config.control_address,
        CONTROL_FRAME_LIMIT,
        config.connect_timeout,
    )?;
    send_control(
        &mut control,
        Envelope {
            version: proposed,
            session_id: SessionId::new(0),
            message: Message::ClientHello(ClientHello {
                sequence: Sequence::new(0),
                version: proposed,
                client_name: CLIENT_NAME,
                capabilities: client_caps,
            }),
        },
        config.handshake_timeout,
        config.poll_interval,
        handoff,
    )?;

    let started = Instant::now();
    let server_hello = loop {
        if handoff.should_stop() {
            return Err(NetworkWorkerError::Stopped);
        }
        if started.elapsed() >= config.handshake_timeout {
            return Err(NetworkWorkerError::HandshakeTimeout);
        }
        let received = match control.try_receive() {
            Ok(received) => received,
            // An exact-version (pre-v0.6) server closes the control stream after
            // reading a hello it cannot accept; the caller may retry older (RFC-0006).
            Err(snail_transport::TransportError::ConnectionClosed) => {
                return Err(NetworkWorkerError::HandshakeClosedByPeer);
            }
            Err(snail_transport::TransportError::Io(error))
                if matches!(
                    error.kind(),
                    io::ErrorKind::ConnectionReset | io::ErrorKind::ConnectionAborted
                ) =>
            {
                return Err(NetworkWorkerError::HandshakeClosedByPeer);
            }
            Err(error) => return Err(error.into()),
        };
        match received {
            ControlReceiveOutcome::Frame(frame) => {
                let envelope = decode_message(frame)?;
                match envelope.message {
                    Message::ServerHello(message)
                        if envelope.session_id == message.session_id
                            && message.session_id.get() != 0
                            && envelope.version == message.accepted_version
                            && accepts_negotiated_version(proposed, message.accepted_version) =>
                    {
                        break message;
                    }
                    _ => {
                        report.invalid_control_frames =
                            report.invalid_control_frames.saturating_add(1);
                        return Err(NetworkWorkerError::InvalidServerHello);
                    }
                }
            }
            ControlReceiveOutcome::WouldBlock => thread::sleep(config.poll_interval),
        }
    };

    let required = CapabilityFlags::HEAD_POSE;
    if !server_hello.capabilities.features.contains(required) {
        return Err(NetworkWorkerError::MissingServerTrackingCapability);
    }
    let negotiated_features = client_caps
        .features
        .intersection(server_hello.capabilities.features);
    let negotiated_codecs = client_caps
        .codecs
        .intersection(server_hello.capabilities.codecs);
    let bind_address = match config.realtime_address {
        SocketAddr::V4(_) => SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0),
        SocketAddr::V6(_) => SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 0),
    };
    let udp = UdpTransport::bind(bind_address, DATAGRAM_LIMIT)?;
    // A keyframe arrives as hundreds of fragments within a few ms while
    // this thread may be parked; the ~200 KiB Android default overflows.
    report.udp_socket_tuning =
        Some(udp.apply_tuning(snail_transport::SocketTuning::pcvr_headset()));
    report.negotiated_minor = Some(server_hello.accepted_version.minor);
    Ok(NetworkSession {
        version: server_hello.accepted_version,
        control,
        udp,
        session_id: server_hello.session_id,
        negotiated_features,
        negotiated_codecs,
    })
}

#[allow(clippy::too_many_arguments)]
fn run_session<F>(
    config: NetworkWorkerConfig,
    handoff: &TrackingHandoff,
    video_handoff: &VideoHandoff,
    haptic_handoff: &HapticHandoff,
    remote_settings: &RemoteSettingsHandle,
    desktop: &DesktopHandle,
    target: &ServerTargetHandle,
    target_revision: u64,
    clock: &F,
    session: &mut NetworkSession,
    report: &mut NetworkWorkerReport,
    phases: &mut SessionPhases<'_>,
) -> Result<(), NetworkWorkerError>
where
    F: Fn() -> Result<TimestampNs, String>,
{
    let mut tracking_sequence = Sequence::new(0);
    let mut heartbeat_sequence = Sequence::new(0);
    let mut sync_sequence = Sequence::new(0);
    let mut pointer_motion_sequence = Sequence::new(0);
    let mut pending_sync: Option<(Sequence, TimestampNs, Instant)> = None;
    let mut next_heartbeat = Instant::now();
    let mut next_sync = Instant::now();
    let mut next_feedback = Instant::now() + Duration::from_millis(200);
    let mut next_ssw_telemetry = Instant::now() + SSW_TELEMETRY_INTERVAL;
    let mut ssw_telemetry_sequence = Sequence::new(0);
    let mut ssw_log_ticks = 0_u64;
    let mut receive_buffer = [0_u8; DATAGRAM_LIMIT];
    let mut last_generation = None;
    let mut last_peer_response = Instant::now();
    let mut active_stream: Option<ActiveSyntheticStream> = None;
    let mut active_layer: Option<ActiveLayer> = None;
    let sync_config =
        ClockSyncConfig::new(16, 4, DurationNs::new(12_000_000)).expect("valid quest sync config");
    let mut clock_estimator = ClockSyncEstimator::new(ClockDomain::Headset, sync_config);
    let mut settings_sequence = Sequence::new(0);
    let mut desktop_overlay_sequence = Sequence::new(0);
    let mut uplink_mic_sequence = Sequence::new(0);
    let audio_negotiated = capability_negotiated(
        session.version,
        session.negotiated_features,
        CapabilityFlags::AUDIO_V1,
    );
    let mic_negotiated = capability_negotiated(
        session.version,
        session.negotiated_features,
        CapabilityFlags::MIC_V1,
    );
    let audio_runtime = snail_audio::QuestAudioRuntime::start_with(audio_negotiated, mic_negotiated);
    let mut was_streaming = false;
    video_handoff.clear_clock_mapper();

    loop {
        let is_streaming = active_stream.is_some();
        if was_streaming && !is_streaming {
            audio_runtime.reset();
        }
        was_streaming = is_streaming;
        phases.observe(report, is_streaming);
        // Stopping the app and choosing another PC end the session the same
        // way: the PC is told, so it frees the headset slot at once.
        if handoff.should_stop() || target.revision() != target_revision {
            finish_stream(&mut active_stream, video_handoff, report);
            video_handoff.clear_clock_mapper();
            let _ = try_send_disconnect(session, config.poll_interval);
            return Ok(());
        }

        match session.control.try_receive() {
            Ok(ControlReceiveOutcome::Frame(frame)) => {
                let envelope = decode_message(frame)?;
                if envelope.session_id != session.session_id {
                    report.invalid_control_frames = report.invalid_control_frames.saturating_add(1);
                } else if matches!(envelope.message, Message::Disconnect(_)) {
                    finish_stream(&mut active_stream, video_handoff, report);
                    video_handoff.clear_clock_mapper();
                    return Err(NetworkWorkerError::PeerDisconnected);
                } else if matches!(envelope.message, Message::StreamersStatus(_)) {
                    last_peer_response = Instant::now();
                    let accepted = message_permitted(
                        session.version,
                        session.negotiated_features,
                        &envelope.message,
                    ) && remote_settings.receive(&envelope.message);
                    if !accepted {
                        report.invalid_control_frames =
                            report.invalid_control_frames.saturating_add(1);
                    }
                } else if matches!(
                    envelope.message,
                    Message::SettingsSnapshot(_) | Message::SettingsResult(_)
                ) {
                    last_peer_response = Instant::now();
                    let accepted = message_permitted(
                        session.version,
                        session.negotiated_features,
                        &envelope.message,
                    ) && remote_settings.receive(&envelope.message);
                    if accepted {
                        sync_audio_settings_from_message(&audio_runtime, &envelope.message);
                        sync_ssw_settings_from_message(video_handoff.ssw(), &envelope.message);
                    } else {
                        report.invalid_control_frames =
                            report.invalid_control_frames.saturating_add(1);
                    }
                } else if let Message::DesktopLayerStream(layer) = envelope.message {
                    last_peer_response = Instant::now();
                    if message_permitted(
                        session.version,
                        session.negotiated_features,
                        &envelope.message,
                    ) && desktop.layer().available()
                    {
                        handle_desktop_layer_stream(
                            layer,
                            desktop,
                            &mut active_layer,
                            session,
                            report,
                        )?;
                    } else {
                        report.invalid_control_frames =
                            report.invalid_control_frames.saturating_add(1);
                    }
                } else if let Message::SourceList(list) = &envelope.message {
                    last_peer_response = Instant::now();
                    if message_permitted(
                        session.version,
                        session.negotiated_features,
                        &envelope.message,
                    ) {
                        desktop.set_monitors(
                            list.sources
                                .iter()
                                .map(|source| DesktopMonitor {
                                    id: source.id,
                                    name: source.name.to_owned(),
                                    width: source.width,
                                    height: source.height,
                                    refresh_millihz: source.refresh_millihz,
                                })
                                .collect(),
                        );
                    } else {
                        report.invalid_control_frames =
                            report.invalid_control_frames.saturating_add(1);
                    }
                } else {
                    let message = match envelope.message {
                        // Desktop content only in sessions that negotiated
                        // DESKTOP_V1 (UX-11).
                        Message::StreamStart(start)
                            if message_permitted(
                                session.version,
                                session.negotiated_features,
                                &envelope.message,
                            ) =>
                        {
                            SessionControl::StreamStart(start)
                        }
                        Message::StreamStop(stop) => SessionControl::StreamStop(stop),
                        _ => SessionControl::Invalid,
                    };
                    last_peer_response = Instant::now();
                    handle_session_control(
                        message,
                        config,
                        handoff,
                        video_handoff,
                        desktop,
                        session,
                        report,
                        &mut active_stream,
                    )?;
                }
            }
            Ok(ControlReceiveOutcome::WouldBlock) => {}
            Err(error) => return Err(error.into()),
        }
        if let Some(source_id) = desktop.take_selection() {
            send_source_select(session, source_id, &mut settings_sequence, config, handoff)?;
        }
        // Motion first: a click must land where the cursor already is (the
        // menu holds a press back one frame when it needs a new motion).
        if let Some((source_id, u, v)) = desktop.take_pointer_motion() {
            let next = Sequence::new(pointer_motion_sequence.get().wrapping_add(1));
            let message = Message::PointerMotion(snail_protocol::PointerMotion {
                sequence: next,
                source_id,
                u,
                v,
            });
            if message_permitted(session.version, session.negotiated_features, &message) {
                pointer_motion_sequence = next;
                let now = read_clock(clock)?;
                let _ = send_realtime(
                    session,
                    config.realtime_address,
                    now,
                    Channel::Telemetry,
                    next,
                    message,
                    None,
                )?;
            }
        }
        while let Some((button, pressed)) = desktop.take_pointer_button() {
            send_pointer_button(
                session,
                button,
                pressed,
                &mut settings_sequence,
                config,
                handoff,
            )?;
        }
        while let Some((key, pressed)) = desktop.take_key_event() {
            send_key_event(
                session,
                key,
                pressed,
                &mut settings_sequence,
                config,
                handoff,
            )?;
        }
        if let Some((dx, dy)) = desktop.take_pointer_scroll() {
            send_pointer_scroll(session, dx, dy, &mut settings_sequence, config, handoff)?;
        }
        if let Some(overlay) = desktop.take_overlay_reliable() {
            send_desktop_overlay_control(
                session,
                overlay,
                &mut desktop_overlay_sequence,
                config,
                handoff,
            )?;
        }
        if let Some(overlay) = desktop.take_overlay_realtime() {
            let next = Sequence::new(desktop_overlay_sequence.get().wrapping_add(1));
            let message = Message::DesktopOverlay(snail_protocol::DesktopOverlay {
                sequence: next,
                source_id: overlay.source_id,
                visible: overlay.visible,
                position: overlay.position,
                orientation: overlay.orientation,
                size: overlay.size,
            });
            if message_permitted(session.version, session.negotiated_features, &message) {
                desktop_overlay_sequence = next;
                let now = read_clock(clock)?;
                let _ = send_realtime(
                    session,
                    config.realtime_address,
                    now,
                    Channel::Telemetry,
                    next,
                    message,
                    None,
                )?;
            }
        }
        if remote_settings.has_outgoing() {
            send_settings(
                session,
                remote_settings,
                &mut settings_sequence,
                config,
                handoff,
            )?;
        }

        for _ in 0..MAX_DATAGRAMS_PER_TICK {
            match session.udp.try_receive_from(&mut receive_buffer)? {
                ReceiveOutcome::Received { bytes, peer } => {
                    let t4 = read_clock(clock)?;
                    if peer != config.realtime_address {
                        report.invalid_datagrams = report.invalid_datagrams.saturating_add(1);
                        session.udp.record_invalid();
                    } else if handle_realtime_response(
                        &receive_buffer[..bytes],
                        t4,
                        config,
                        handoff,
                        session,
                        report,
                        &mut pending_sync,
                        &mut clock_estimator,
                        active_stream.as_mut(),
                        active_layer.as_mut(),
                        desktop.layer(),
                        video_handoff,
                        haptic_handoff,
                        &audio_runtime,
                    )? {
                        last_peer_response = Instant::now();
                    }
                }
                ReceiveOutcome::WouldBlock => break,
            }
        }
        if mic_negotiated {
            if let Some(active) = active_stream.as_ref() {
                for _ in 0..8 {
                    let Some(frame) = audio_runtime.try_pop_uplink_mic_frame() else {
                        break;
                    };
                    let next = Sequence::new(uplink_mic_sequence.get().wrapping_add(1));
                    let now = read_clock(clock)?;
                    let outcome = send_realtime(
                        session,
                        config.realtime_address,
                        now,
                        Channel::Telemetry,
                        next,
                        Message::AudioPacket(AudioPacket {
                            sequence: next,
                            stream_id: active.start.stream_id,
                            direction: AudioDirection::UplinkMic,
                            codec: AudioCodecId::PcmS16Le,
                            channels: snail_audio::UPLINK_MIC_CHANNELS,
                            sample_rate_hz: DEFAULT_AUDIO_SAMPLE_RATE_HZ,
                            frame_samples: DEFAULT_AUDIO_FRAME_SAMPLES,
                            payload: &frame,
                        }),
                        None,
                    )?;
                    uplink_mic_sequence = next;
                    if matches!(outcome, SendOutcome::Sent { .. }) {
                        report.uplink_mic_packets_sent =
                            report.uplink_mic_packets_sent.saturating_add(1);
                    }
                }
            }
        }
        if let Some(active) = active_stream.as_mut() {
            let drops_before = recovery_drop_count(active.assembler.report());
            let reference_losses_before = active.assembler.report().reference_loss_events;
            active.assembler.expire(read_clock(clock)?)?;
            let mut continuity_losses = 0_u64;
            if config.avc_fixture_sink
                && active.assembler.report().reference_loss_events > reference_losses_before
            {
                if !active.awaiting_independent_frame {
                    video_handoff.request_decoder_flush();
                }
                active.awaiting_independent_frame = true;
            }
            let sink_recovery = video_handoff.take_decoder_recovery_requests();
            if config.avc_fixture_sink && sink_recovery > 0 {
                active.awaiting_independent_frame = true;
                continuity_losses = continuity_losses.saturating_add(sink_recovery);
            }
            request_recovery_after_drop(
                drops_before,
                continuity_losses,
                config,
                handoff,
                session,
                report,
                active,
            )?;
        }
        if let Some(layer) = active_layer.as_mut() {
            let drops_before = recovery_drop_count(layer.assembler.report());
            layer.assembler.expire(read_clock(clock)?)?;
            if recovery_drop_count(layer.assembler.report()) > drops_before {
                layer.loss_pending = true;
            }
            if desktop.layer().take_keyframe_request() {
                layer.loss_pending = true;
            }
            request_layer_keyframe(layer, config, handoff, session)?;
        }

        if pending_sync
            .is_some_and(|(_, _, started)| started.elapsed() >= config.clock_sync_timeout)
        {
            pending_sync = None;
            report.clock_sync_timeouts = report.clock_sync_timeouts.saturating_add(1);
        }

        if last_peer_response.elapsed() >= config.peer_timeout {
            finish_stream(&mut active_stream, video_handoff, report);
            video_handoff.clear_clock_mapper();
            return Err(NetworkWorkerError::PeerTimedOut);
        }

        let now_instant = Instant::now();
        if now_instant >= next_heartbeat {
            let now = read_clock(clock)?;
            let outcome = send_realtime(
                session,
                config.realtime_address,
                now,
                Channel::Heartbeat,
                heartbeat_sequence,
                Message::Heartbeat(Heartbeat {
                    sequence: heartbeat_sequence,
                    local_time: now,
                }),
                None,
            )?;
            if matches!(outcome, SendOutcome::Sent { .. }) {
                report.heartbeats_sent = report.heartbeats_sent.saturating_add(1);
            }
            heartbeat_sequence = heartbeat_sequence.next();
            next_heartbeat = now_instant + config.heartbeat_interval;
        }

        if pending_sync.is_none() && now_instant >= next_sync {
            let t1 = read_clock(clock)?;
            let outcome = send_realtime(
                session,
                config.realtime_address,
                t1,
                Channel::ClockSync,
                sync_sequence,
                Message::ClockSyncRequest(ClockSyncRequest {
                    sequence: sync_sequence,
                    t1,
                }),
                None,
            )?;
            if matches!(outcome, SendOutcome::Sent { .. }) {
                pending_sync = Some((sync_sequence, t1, Instant::now()));
                report.clock_sync_requests_sent = report.clock_sync_requests_sent.saturating_add(1);
            }
            sync_sequence = sync_sequence.next();
            next_sync = now_instant + config.clock_sync_interval;
        }

        if now_instant >= next_feedback {
            if let Some(active) = active_stream.as_mut() {
                let fb_now = read_clock(clock)?;
                let asm = active.assembler.report();
                let dropped_frames = asm
                    .incomplete_frames_expired
                    .saturating_add(asm.incomplete_frames_evicted)
                    .saturating_add(asm.incomplete_frames_dropped_after_completion);
                let fb_seq = active.next_feedback_sequence;
                let fb = VideoFeedback {
                    sequence: fb_seq,
                    stream_id: active.start.stream_id,
                    observed_time: fb_now,
                    expected_packets: active.packet_tracker.expected_packets,
                    received_packets: active.packet_tracker.received_packets,
                    packet_shortfall: active.packet_tracker.shortfall(),
                    duplicate_packets: active.packet_tracker.duplicate_packets,
                    reordered_packets: active.packet_tracker.reordered_packets,
                    completed_frames: asm.frames_completed,
                    dropped_frames,
                    maximum_sequence_gap: active.packet_tracker.maximum_sequence_gap,
                };
                if let Ok(SendOutcome::Sent { .. }) = send_realtime(
                    session,
                    config.realtime_address,
                    fb_now,
                    Channel::Telemetry,
                    fb_seq,
                    Message::VideoFeedback(fb),
                    None,
                ) {
                    report.video_feedbacks_sent = report.video_feedbacks_sent.saturating_add(1);
                }
                active.next_feedback_sequence = fb_seq.next();

                let (lat_snap, present_late_drops) = video_handoff.telemetry_snapshot();
                let est = clock_estimator.estimate();
                let tel_seq = active.next_telemetry_sequence;
                let tel = ClientTelemetry {
                    sequence: tel_seq,
                    stream_id: active.start.stream_id,
                    observed_time: fb_now,
                    rtt_ns: est.map_or(0, |e| e.best_rtt.as_nanos()),
                    clock_uncertainty_ns: est.map_or(0, |e| e.uncertainty.as_nanos()),
                    presentation_late_drops: present_late_drops,
                    reassembly: quantiles_from_summary(lat_snap.quest_reassembly),
                    decode: quantiles_from_summary(lat_snap.quest_decode),
                    ahb_convert: quantiles_from_summary(lat_snap.quest_ahb_convert),
                    pose_age_at_present: quantiles_from_summary(lat_snap.pose_age_at_present),
                    source_mapped_to_present: quantiles_from_summary(
                        lat_snap.source_mapped_to_present,
                    ),
                    lan_source_to_receive: quantiles_from_summary(lat_snap.lan_source_to_receive),
                };
                if let Ok(SendOutcome::Sent { .. }) = send_realtime(
                    session,
                    config.realtime_address,
                    fb_now,
                    Channel::Telemetry,
                    tel_seq,
                    Message::ClientTelemetry(tel),
                    None,
                ) {
                    report.client_telemetries_sent =
                        report.client_telemetries_sent.saturating_add(1);
                }
                active.next_telemetry_sequence = tel_seq.next();
            }
            next_feedback = now_instant + Duration::from_millis(200);
        }

        if now_instant >= next_ssw_telemetry {
            next_ssw_telemetry = now_instant + SSW_TELEMETRY_INTERVAL;
            let ssw = video_handoff.ssw();
            if ssw.negotiated() && active_stream.is_some() {
                let sequence = ssw_telemetry_sequence;
                ssw_telemetry_sequence = sequence.next();
                if let Ok(SendOutcome::Sent { .. }) = send_realtime(
                    session,
                    config.realtime_address,
                    read_clock(clock)?,
                    Channel::Telemetry,
                    sequence,
                    Message::SswTelemetry(ssw.telemetry()),
                    None,
                ) {
                    report.ssw_telemetries_sent = report.ssw_telemetries_sent.saturating_add(1);
                }
                ssw_log_ticks += 1;
                if ssw_log_ticks % SSW_LOG_EVERY_TICKS == 1 {
                    let summary = ssw.summary();
                    let telemetry = ssw.telemetry();
                    log::info!(
                        "SSW fields: chunks={} completed={} incomplete={} late={} rejected={} lead_p50_us={:?} synth={} real={} skip_no_field={} skip_cut={} skip_prev={} skip_revision={} skip_ratio={} warp_us_p50={} p95={}",
                        report.ssw_chunks_received,
                        summary.fields_completed,
                        summary.fields_incomplete,
                        summary.late_field,
                        summary.chunks_rejected,
                        summary.lead_us_p50,
                        telemetry.synth_frames,
                        telemetry.real_frames,
                        telemetry.skip_no_field,
                        telemetry.skip_scene_cut,
                        telemetry.skip_prev_mismatch,
                        telemetry.skip_revision,
                        telemetry.skip_ratio,
                        telemetry.warp_gpu_us_p50,
                        telemetry.warp_gpu_us_p95
                    );
                }
            }
        }

        if let Some((snapshot, inputs)) = handoff.take_with_controls() {
            report.tracking_taken = report.tracking_taken.saturating_add(1);
            let now = read_clock(clock)?;
            let deadline = tracking_deadline(snapshot, now, config.maximum_tracking_age)?;
            let Some(deadline) = deadline else {
                report.tracking_expired = report.tracking_expired.saturating_add(1);
                tracking_sequence = tracking_sequence.next();
                continue;
            };
            if record_generation(
                &mut last_generation,
                snapshot.reference_space_generation.get(),
                report,
            ) {
                if let Some(active) = active_stream.as_mut() {
                    active.assembler.stop();
                    video_handoff.begin_generation();
                    if config.avc_fixture_sink {
                        active.awaiting_independent_frame = true;
                        active.last_good_frame = FrameId::new(0);
                        active.recovery_outstanding = false;
                        active.recovery_requested_at = None;
                        active.recovery_first_requested_at = None;
                        let drops_before = recovery_drop_count(active.assembler.report());
                        request_recovery_after_drop(
                            drops_before,
                            1,
                            config,
                            handoff,
                            session,
                            report,
                            active,
                        )?;
                    }
                }
            }
            let packet = tracking_packet(
                snapshot,
                inputs,
                tracking_sequence,
                session.negotiated_features,
            );
            let outcome = send_realtime(
                session,
                config.realtime_address,
                now,
                Channel::Tracking,
                tracking_sequence,
                Message::Tracking(packet),
                Some(deadline),
            )?;
            report.tracking_encoded = report.tracking_encoded.saturating_add(1);
            report.record_tracking_send(outcome);
            tracking_sequence = tracking_sequence.next();
            continue;
        }

        if active_stream.is_some() {
            let poll_budget = config.poll_interval.min(Duration::from_micros(250));
            let _ = session.udp.poll_readable(poll_budget);
        } else {
            handoff.wait(config.poll_interval);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_session_control(
    message: SessionControl,
    config: NetworkWorkerConfig,
    handoff: &TrackingHandoff,
    video_handoff: &VideoHandoff,
    desktop: &DesktopHandle,
    session: &mut NetworkSession,
    report: &mut NetworkWorkerReport,
    active_stream: &mut Option<ActiveSyntheticStream>,
) -> Result<(), NetworkWorkerError> {
    match message {
        SessionControl::StreamStart(start) => {
            let supported = start.config_revision != 0
                && config.accepts_video(start.configuration, start.content)
                && session
                    .negotiated_codecs
                    .contains(start.configuration.codec);
            if !supported {
                report.invalid_control_frames = report.invalid_control_frames.saturating_add(1);
                return Ok(());
            }
            if let Some(active) = active_stream.as_ref() {
                if active.start == start {
                    report.duplicate_stream_starts =
                        report.duplicate_stream_starts.saturating_add(1);
                    send_stream_ready(session, start, config, handoff)?;
                    report.stream_ready_sent = report.stream_ready_sent.saturating_add(1);
                    return Ok(());
                }
                let stale_same_stream = start.stream_id == active.start.stream_id
                    && start.config_revision <= active.start.config_revision;
                if stale_same_stream {
                    report.invalid_control_frames = report.invalid_control_frames.saturating_add(1);
                    return Ok(());
                }
            }
            if let Some(mut previous) = active_stream.take() {
                previous.assembler.stop();
                report
                    .video_assembly
                    .accumulate(previous.assembler.report());
            }
            let mut assembler = SyntheticAssembler::new(AssemblerConfig {
                maximum_frame_bytes: if config.pcvr_avc_sbs || config.avc_native_sink {
                    crate::video::MAX_PCVR_FRAME_BYTES
                } else if config.avc_fixture_sink {
                    64 * 1024
                } else {
                    crate::video::SYNTHETIC_FRAME_BYTES
                },
                exact_frame_bytes: if config.avc_fixture_sink {
                    None
                } else {
                    Some(crate::video::SYNTHETIC_FRAME_BYTES)
                },
                stream_id: start.stream_id,
                config_revision: start.config_revision,
                initial_frame_id: start.initial_frame_id,
                maximum_incomplete_age: DurationNs::new(50_000_000),
                presentation_safety_margin: DurationNs::new(2_000_000),
            })?;
            if !interleaved_fec_negotiated(session.version, session.negotiated_features) {
                assembler.disable_parity_recovery();
            }
            video_handoff.set_negotiated_stream(
                start.configuration.stream.width_pixels(),
                start.configuration.stream.height_pixels(),
                start.configuration.codec,
            );
            let showing = match start.content {
                snail_protocol::StreamContent::Immersive => None,
                snail_protocol::StreamContent::Desktop { source_id } => Some(source_id),
            };
            // Set before the new generation so its first frame is presented right.
            video_handoff.set_desktop_source(showing);
            desktop.set_showing(showing);
            let _ = video_handoff.take_decoder_recovery_requests();
            video_handoff.begin_generation();
            // Frame ids of a new stream may restart; old fields never apply.
            video_handoff.ssw().begin_stream(start.config_revision);
            send_stream_ready(session, start, config, handoff)?;
            *active_stream = Some(ActiveSyntheticStream {
                start,
                assembler,
                recovery_outstanding: false,
                recovery_requested_at: None,
                recovery_first_requested_at: None,
                last_good_frame: FrameId::new(0),
                awaiting_independent_frame: config.avc_fixture_sink,
                next_recovery_sequence: Sequence::new(2),
                packet_tracker: VideoPacketTracker::default(),
                next_feedback_sequence: Sequence::new(0),
                next_telemetry_sequence: Sequence::new(0),
            });
            report.stream_starts = report.stream_starts.saturating_add(1);
            report.stream_ready_sent = report.stream_ready_sent.saturating_add(1);
        }
        SessionControl::StreamStop(stop) => {
            if active_stream
                .as_ref()
                .is_some_and(|active| active.start.stream_id == stop.stream_id)
            {
                finish_stream(active_stream, video_handoff, report);
                report.stream_stops = report.stream_stops.saturating_add(1);
            } else {
                report.invalid_control_frames = report.invalid_control_frames.saturating_add(1);
            }
        }
        SessionControl::Invalid => {
            report.invalid_control_frames = report.invalid_control_frames.saturating_add(1);
        }
    }
    Ok(())
}

/// Sends what the menu queued: a settings query or update (v0.7 only).
fn send_settings(
    session: &mut NetworkSession,
    remote_settings: &RemoteSettingsHandle,
    sequence: &mut Sequence,
    config: NetworkWorkerConfig,
    handoff: &TrackingHandoff,
) -> Result<(), NetworkWorkerError> {
    let next = Sequence::new(sequence.get().wrapping_add(1));
    let Some(outgoing) = remote_settings.take_outgoing(next) else {
        return Ok(());
    };
    *sequence = next;
    let message = match &outgoing {
        Outgoing::Query => Message::SettingsQuery(SettingsQuery { sequence: next }),
        Outgoing::Update {
            base_revision,
            changes,
        } => Message::SettingsUpdate(SettingsUpdate {
            sequence: next,
            base_revision: *base_revision,
            changes: WireList::new(changes),
        }),
        Outgoing::Clip(command) => Message::ClipCommand(*command),
    };
    // The handle only queues messages in sessions that negotiated settings.
    if !message_permitted(session.version, session.negotiated_features, &message) {
        remote_settings.cancel_rejected_outgoing(next);
        return Ok(());
    }
    send_control(
        &mut session.control,
        Envelope {
            version: session.version,
            session_id: session.session_id,
            message,
        },
        config.handshake_timeout,
        config.poll_interval,
        handoff,
    )
}

/// Asks the PC to show another monitor (v0.7 with `DESKTOP_V1` only).
fn send_source_select(
    session: &mut NetworkSession,
    source_id: u32,
    sequence: &mut Sequence,
    config: NetworkWorkerConfig,
    handoff: &TrackingHandoff,
) -> Result<(), NetworkWorkerError> {
    let next = Sequence::new(sequence.get().wrapping_add(1));
    let message = Message::SourceSelect(snail_protocol::SourceSelect {
        sequence: next,
        source_id,
    });
    if !message_permitted(session.version, session.negotiated_features, &message) {
        return Ok(());
    }
    *sequence = next;
    send_control(
        &mut session.control,
        Envelope {
            version: session.version,
            session_id: session.session_id,
            message,
        },
        config.handshake_timeout,
        config.poll_interval,
        handoff,
    )
}

fn send_pointer_button(
    session: &mut NetworkSession,
    button: snail_protocol::PointerButtonId,
    pressed: bool,
    sequence: &mut Sequence,
    config: NetworkWorkerConfig,
    handoff: &TrackingHandoff,
) -> Result<(), NetworkWorkerError> {
    let next = Sequence::new(sequence.get().wrapping_add(1));
    let message = Message::PointerButton(snail_protocol::PointerButton {
        sequence: next,
        button,
        pressed,
    });
    if !message_permitted(session.version, session.negotiated_features, &message) {
        return Ok(());
    }
    *sequence = next;
    send_control(
        &mut session.control,
        Envelope {
            version: session.version,
            session_id: session.session_id,
            message,
        },
        config.handshake_timeout,
        config.poll_interval,
        handoff,
    )
}

fn send_key_event(
    session: &mut NetworkSession,
    key: u16,
    pressed: bool,
    sequence: &mut Sequence,
    config: NetworkWorkerConfig,
    handoff: &TrackingHandoff,
) -> Result<(), NetworkWorkerError> {
    let next = Sequence::new(sequence.get().wrapping_add(1));
    let message = Message::KeyEvent(snail_protocol::KeyEvent {
        sequence: next,
        key,
        pressed,
    });
    if !message_permitted(session.version, session.negotiated_features, &message) {
        return Ok(());
    }
    *sequence = next;
    send_control(
        &mut session.control,
        Envelope {
            version: session.version,
            session_id: session.session_id,
            message,
        },
        config.handshake_timeout,
        config.poll_interval,
        handoff,
    )
}

fn send_pointer_scroll(
    session: &mut NetworkSession,
    dx: f32,
    dy: f32,
    sequence: &mut Sequence,
    config: NetworkWorkerConfig,
    handoff: &TrackingHandoff,
) -> Result<(), NetworkWorkerError> {
    let next = Sequence::new(sequence.get().wrapping_add(1));
    let message = Message::PointerScroll(snail_protocol::PointerScroll {
        sequence: next,
        dx,
        dy,
    });
    if !message_permitted(session.version, session.negotiated_features, &message) {
        return Ok(());
    }
    *sequence = next;
    send_control(
        &mut session.control,
        Envelope {
            version: session.version,
            session_id: session.session_id,
            message,
        },
        config.handshake_timeout,
        config.poll_interval,
        handoff,
    )
}

fn send_desktop_overlay_control(
    session: &mut NetworkSession,
    overlay: crate::desktop::DesktopOverlayUpdate,
    sequence: &mut Sequence,
    config: NetworkWorkerConfig,
    handoff: &TrackingHandoff,
) -> Result<(), NetworkWorkerError> {
    let next = Sequence::new(sequence.get().wrapping_add(1));
    let message = Message::DesktopOverlay(snail_protocol::DesktopOverlay {
        sequence: next,
        source_id: overlay.source_id,
        visible: overlay.visible,
        position: overlay.position,
        orientation: overlay.orientation,
        size: overlay.size,
    });
    if !message_permitted(session.version, session.negotiated_features, &message) {
        return Ok(());
    }
    *sequence = next;
    send_control(
        &mut session.control,
        Envelope {
            version: session.version,
            session_id: session.session_id,
            message,
        },
        config.handshake_timeout,
        config.poll_interval,
        handoff,
    )
}

fn send_stream_ready(
    session: &mut NetworkSession,
    start: StreamStart,
    config: NetworkWorkerConfig,
    handoff: &TrackingHandoff,
) -> Result<(), NetworkWorkerError> {
    send_control(
        &mut session.control,
        Envelope {
            version: session.version,
            session_id: session.session_id,
            message: Message::StreamReady(StreamReady {
                sequence: start.sequence,
                stream_id: start.stream_id,
                config_revision: start.config_revision,
            }),
        },
        config.handshake_timeout,
        config.poll_interval,
        handoff,
    )
}

fn finish_stream(
    active_stream: &mut Option<ActiveSyntheticStream>,
    video_handoff: &VideoHandoff,
    report: &mut NetworkWorkerReport,
) {
    if let Some(mut active) = active_stream.take() {
        active.assembler.stop();
        report.video_assembly.accumulate(active.assembler.report());
        video_handoff.end_generation();
    }
}

fn sync_ssw_settings_from_message(ssw: &crate::ssw::SswLink, message: &Message<'_>) {
    let Message::SettingsSnapshot(snapshot) = message else {
        return;
    };
    for descriptor in snapshot.settings.iter() {
        if let (SettingId::SSW_MODE, SettingValue::Enum(index)) = (descriptor.id, descriptor.value)
        {
            ssw.set_mode(snail_ssw::SswMode::from_setting(index).unwrap_or(snail_ssw::SswMode::Off));
        }
    }
}

fn sync_audio_settings_from_message(
    audio_runtime: &snail_audio::QuestAudioRuntime,
    message: &Message<'_>,
) {
    let Message::SettingsSnapshot(snapshot) = message else {
        return;
    };
    for descriptor in snapshot.settings.iter() {
        match (descriptor.id, descriptor.value) {
            (SettingId::AUDIO_ENABLED, SettingValue::Bool(enabled)) => {
                audio_runtime.set_audio_enabled(enabled);
            }
            (SettingId::AUDIO_VOLUME_PERCENT, SettingValue::U32(percent)) => {
                audio_runtime.set_audio_volume_percent(percent);
            }
            (SettingId::MIC_ENABLED, SettingValue::Bool(enabled)) => {
                audio_runtime.set_mic_enabled(enabled);
            }
            (SettingId::MIC_GAIN_PERCENT, SettingValue::U32(percent)) => {
                audio_runtime.set_mic_gain_percent(percent);
            }
            _ => {}
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_realtime_response(
    bytes: &[u8],
    t4: TimestampNs,
    config: NetworkWorkerConfig,
    handoff: &TrackingHandoff,
    session: &mut NetworkSession,
    report: &mut NetworkWorkerReport,
    pending_sync: &mut Option<(Sequence, TimestampNs, Instant)>,
    clock_estimator: &mut ClockSyncEstimator,
    active_stream: Option<&mut ActiveSyntheticStream>,
    active_layer: Option<&mut ActiveLayer>,
    layer_link: &crate::desktop_layer::DesktopLayerLink,
    video_handoff: &VideoHandoff,
    haptic_handoff: &HapticHandoff,
    audio_runtime: &snail_audio::QuestAudioRuntime,
) -> Result<bool, NetworkWorkerError> {
    let envelope = match decode_message(bytes) {
        Ok(envelope)
            if envelope.session_id == session.session_id && envelope.version == session.version =>
        {
            envelope
        }
        Ok(_) | Err(_) => {
            report.invalid_datagrams = report.invalid_datagrams.saturating_add(1);
            session.udp.record_invalid();
            return Ok(false);
        }
    };
    if let Message::HapticFeedback(haptic) = envelope.message {
        session.udp.record_received(Channel::Telemetry, bytes.len());
        let _ = haptic_handoff.try_push(HapticPulse {
            controller_id: haptic.controller_id,
            duration_ns: haptic.duration_ns,
            frequency_hz: haptic.frequency_hz,
            amplitude: haptic.amplitude,
        });
        return Ok(true);
    }
    if let Message::AudioPacket(packet) = envelope.message {
        if packet.direction == AudioDirection::Downlink
            && capability_negotiated(
                session.version,
                session.negotiated_features,
                CapabilityFlags::AUDIO_V1,
            )
            && audio_runtime.push_downlink_packet(&packet)
        {
            session.udp.record_received(Channel::Telemetry, bytes.len());
            report.downlink_audio_packets_received =
                report.downlink_audio_packets_received.saturating_add(1);
            return Ok(true);
        }
        report.invalid_datagrams = report.invalid_datagrams.saturating_add(1);
        session.udp.record_invalid();
        return Ok(false);
    }
    if let Message::MotionFieldChunk(chunk) = envelope.message {
        // RFC-0007 §2: only a v0.8+ session that negotiated SSW_V1 receives
        // fields; anything else is dropped and counted, never fatal.
        if video_handoff.ssw().negotiated() {
            session.udp.record_received(Channel::Telemetry, bytes.len());
            report.ssw_chunks_received = report.ssw_chunks_received.saturating_add(1);
            video_handoff.ssw().push_chunk(&chunk, Instant::now());
            return Ok(true);
        }
        report.invalid_datagrams = report.invalid_datagrams.saturating_add(1);
        session.udp.record_invalid();
        return Ok(false);
    }
    match envelope.message {
        Message::Video(packet) => {
            return process_video_datagram(
                packet.sequence,
                bytes.len(),
                t4,
                config,
                handoff,
                session,
                report,
                active_stream,
                video_handoff,
                |assembler, now| assembler.push(packet, now),
            );
        }
        Message::VideoShard(packet)
            if active_layer
                .as_ref()
                .is_some_and(|layer| layer.stream.stream_id == packet.stream_id.get()) =>
        {
            let layer = active_layer.expect("checked above");
            return Ok(process_layer_shard(
                packet,
                bytes.len(),
                t4,
                session,
                report,
                layer,
                layer_link,
            ));
        }
        Message::VideoShard(packet)
            if layer_link.available()
                && active_stream
                    .as_ref()
                    .is_some_and(|active| active.start.stream_id != packet.stream_id) =>
        {
            // Early (UDP arriving before TCP DesktopLayerStream) or trailing
            // shards of a stopped/reconfigured desktop layer stream: ignore so
            // they do not inflate the main eye stream's invalid_datagrams.
            return Ok(true);
        }
        Message::VideoShard(packet) => {
            return process_video_datagram(
                packet.sequence,
                bytes.len(),
                t4,
                config,
                handoff,
                session,
                report,
                active_stream,
                video_handoff,
                |assembler, now| assembler.push_shard(packet, now),
            );
        }
        _ => {}
    }
    let Message::ClockSyncResponse(response) = envelope.message else {
        report.invalid_datagrams = report.invalid_datagrams.saturating_add(1);
        session.udp.record_invalid();
        return Ok(false);
    };
    let Some((sequence, t1, _)) = *pending_sync else {
        report.invalid_datagrams = report.invalid_datagrams.saturating_add(1);
        return Ok(false);
    };
    if response.sequence != sequence || response.t1 != t1 {
        report.invalid_datagrams = report.invalid_datagrams.saturating_add(1);
        return Ok(false);
    }
    session.udp.record_received(Channel::ClockSync, bytes.len());
    let outcome = send_realtime(
        session,
        config.realtime_address,
        t4,
        Channel::ClockSync,
        sequence,
        Message::ClockSyncComplete(ClockSyncComplete {
            sequence,
            t1,
            t2: response.t2,
            t3: response.t3,
            t4,
        }),
        None,
    )?;
    if matches!(outcome, SendOutcome::Sent { .. }) {
        report.clock_sync_completions_sent = report.clock_sync_completions_sent.saturating_add(1);
    }
    *pending_sync = None;
    if let Ok(sample) = ClockSyncSample::new(t1, response.t2, response.t3, t4) {
        if let Ok(observe) = clock_estimator.observe(sample, t4) {
            match observe {
                ObserveOutcome::Accepted => {
                    report.clock_samples_accepted = report.clock_samples_accepted.saturating_add(1);
                }
                ObserveOutcome::RejectedOutlier { .. } => {
                    report.clock_outliers_rejected =
                        report.clock_outliers_rejected.saturating_add(1);
                }
            }
            if let Some(estimate) = clock_estimator.estimate() {
                if let Ok(mapper) =
                    ClockMapper::new(session.session_id, estimate, QUEST_MAPPING_MAX_AGE)
                {
                    video_handoff.publish_clock_mapper(session.session_id, mapper);
                }
            }
        }
    }
    Ok(true)
}

#[allow(clippy::too_many_arguments)]
fn process_video_datagram<F>(
    packet_seq: Sequence,
    datagram_len: usize,
    t4: TimestampNs,
    config: NetworkWorkerConfig,
    handoff: &TrackingHandoff,
    session: &mut NetworkSession,
    report: &mut NetworkWorkerReport,
    active_stream: Option<&mut ActiveSyntheticStream>,
    video_handoff: &VideoHandoff,
    push_fn: F,
) -> Result<bool, NetworkWorkerError>
where
    F: FnOnce(
        &mut SyntheticAssembler,
        TimestampNs,
    ) -> Result<crate::video::AssemblyUpdate, crate::video::AssemblyError>,
{
    let Some(active) = active_stream else {
        report.invalid_datagrams = report.invalid_datagrams.saturating_add(1);
        session.udp.record_invalid();
        return Ok(false);
    };
    report.video_datagrams_received = report.video_datagrams_received.saturating_add(1);
    let before = active.assembler.report();
    let drops_before = recovery_drop_count(before);
    match push_fn(&mut active.assembler, t4) {
        Ok(update) => {
            active.packet_tracker.record_packet(
                packet_seq,
                update.disposition == crate::video::FragmentDisposition::Duplicate,
            );
            if let Some(reassembly_ns) = update.reassembly_ns {
                video_handoff
                    .observe_quest_reassembly_ns(i64::try_from(reassembly_ns).unwrap_or(i64::MAX));
            }
            session.udp.record_received(Channel::Video, datagram_len);
            let was_awaiting = active.awaiting_independent_frame;
            if config.avc_fixture_sink
                && active.assembler.report().reference_loss_events > before.reference_loss_events
            {
                if !was_awaiting {
                    video_handoff.request_decoder_flush();
                }
                active.awaiting_independent_frame = true;
            }
            let mut continuity_losses = 0_u64;
            if let Some(frame) = update.completed {
                video_handoff.observe_lan_source_to_receive_hs(t4, frame.metadata.source_time);
                let is_keyframe = frame.metadata.flags.contains(FrameFlags::KEYFRAME);
                if config.avc_fixture_sink && !is_keyframe {
                    let missing = missing_frame_ids_since(
                        before.last_completed_frame_id,
                        frame.metadata.frame_id.get(),
                    );
                    if missing > 0 {
                        report.avc_frame_id_gap_events =
                            report.avc_frame_id_gap_events.saturating_add(1);
                        report.avc_missing_frame_ids =
                            report.avc_missing_frame_ids.saturating_add(missing);
                        if !active.awaiting_independent_frame {
                            video_handoff.request_decoder_flush();
                        }
                        active.awaiting_independent_frame = true;
                        continuity_losses = 1;
                    }
                }
                if !admit_independent_frame(
                    &mut active.awaiting_independent_frame,
                    frame.metadata.flags,
                ) {
                    report.dependent_frames_suppressed =
                        report.dependent_frames_suppressed.saturating_add(1);
                    if config.avc_fixture_sink && !active.recovery_outstanding {
                        continuity_losses = 1;
                    }
                } else {
                    let frame_id = frame.metadata.frame_id;
                    let outcome = video_handoff.try_publish(frame);
                    let published_ok = matches!(
                        outcome,
                        VideoPublishOutcome::Published | VideoPublishOutcome::Replaced
                    );
                    if config.avc_fixture_sink
                        && !is_keyframe
                        && outcome != VideoPublishOutcome::Published
                    {
                        if outcome == VideoPublishOutcome::Replaced {
                            video_handoff.request_decoder_flush();
                        }
                        active.awaiting_independent_frame = true;
                        continuity_losses = continuity_losses.saturating_add(1);
                    } else if config.avc_fixture_sink && is_keyframe && !published_ok {
                        active.awaiting_independent_frame = true;
                        continuity_losses = continuity_losses.saturating_add(1);
                    } else {
                        active.last_good_frame = frame_id;
                        if active.recovery_outstanding && is_keyframe {
                            active.recovery_outstanding = false;
                            active.recovery_requested_at = None;
                            if let Some(first_requested_at) =
                                active.recovery_first_requested_at.take()
                            {
                                record_recovery_duration(report, first_requested_at.elapsed());
                            }
                            report.recovery_keyframes_completed =
                                report.recovery_keyframes_completed.saturating_add(1);
                        }
                    }
                }
            }
            request_recovery_after_drop(
                drops_before,
                continuity_losses,
                config,
                handoff,
                session,
                report,
                active,
            )?;
            Ok(true)
        }
        Err(_) => {
            report.invalid_datagrams = report.invalid_datagrams.saturating_add(1);
            session.udp.record_invalid();
            Ok(false)
        }
    }
}

/// `DesktopLayerStream` (v0.10): starts, changes or stops the layer stream.
fn handle_desktop_layer_stream(
    message: snail_protocol::DesktopLayerStream,
    desktop: &DesktopHandle,
    active_layer: &mut Option<ActiveLayer>,
    session: &NetworkSession,
    report: &mut NetworkWorkerReport,
) -> Result<(), NetworkWorkerError> {
    let Some(config) = message.stream else {
        if active_layer.take().is_some() {
            log::info!("SnailXR desktop layer stream stopped by the PC");
        }
        desktop.layer().set_stream(None);
        return Ok(());
    };
    let codec = if config.codec == CodecId::HEVC {
        snail_codec::VideoCodec::Hevc
    } else if config.codec == CodecId::AVC {
        snail_codec::VideoCodec::Avc
    } else {
        report.invalid_control_frames = report.invalid_control_frames.saturating_add(1);
        return Ok(());
    };
    let stream = crate::desktop_layer::LayerStream {
        stream_id: config.stream_id.get(),
        config_revision: config.config_revision,
        codec,
        width: u32::from(config.width),
        height: u32::from(config.height),
    };
    if active_layer
        .as_ref()
        .is_some_and(|active| active.stream == stream)
    {
        return Ok(());
    }
    let mut assembler = SyntheticAssembler::new(AssemblerConfig {
        maximum_frame_bytes: crate::video::MAX_PCVR_FRAME_BYTES,
        exact_frame_bytes: None,
        stream_id: config.stream_id,
        config_revision: config.config_revision,
        initial_frame_id: config.initial_frame_id,
        maximum_incomplete_age: DurationNs::new(100_000_000),
        presentation_safety_margin: DurationNs::new(0),
    })?;
    if !interleaved_fec_negotiated(session.version, session.negotiated_features) {
        assembler.disable_parity_recovery();
    }
    log::info!(
        "SnailXR desktop layer stream started: stream={} rev={} {:?} {}x{} source={}",
        stream.stream_id,
        stream.config_revision,
        stream.codec,
        stream.width,
        stream.height,
        config.source_id
    );
    *active_layer = Some(ActiveLayer {
        stream,
        assembler,
        last_good_frame: FrameId::new(0),
        next_keyframe_sequence: Sequence::new(1),
        last_keyframe_request: None,
        loss_pending: false,
    });
    desktop.layer().set_stream(Some(stream));
    Ok(())
}

/// One `VideoShard` of the layer stream: complete frames go to the decoder.
fn process_layer_shard(
    packet: snail_protocol::VideoShardPacket<'_>,
    datagram_len: usize,
    t4: TimestampNs,
    session: &mut NetworkSession,
    report: &mut NetworkWorkerReport,
    layer: &mut ActiveLayer,
    link: &crate::desktop_layer::DesktopLayerLink,
) -> bool {
    let drops_before = recovery_drop_count(layer.assembler.report());
    match layer.assembler.push_shard(packet, t4) {
        Ok(update) => {
            session.udp.record_received(Channel::Video, datagram_len);
            report.layer_datagrams_received = report.layer_datagrams_received.saturating_add(1);
            if recovery_drop_count(layer.assembler.report()) > drops_before {
                layer.loss_pending = true;
            }
            if let Some(frame) = update.completed {
                let keyframe = frame.metadata.flags.contains(FrameFlags::KEYFRAME);
                let frame_id = frame.metadata.frame_id;
                let queued = link.push_frame(crate::desktop_layer::LayerFrame {
                    config_revision: frame.metadata.config_revision,
                    frame_id: frame_id.get(),
                    keyframe,
                    bytes: frame.bytes,
                });
                if queued {
                    layer.last_good_frame = frame_id;
                    report.layer_frames_completed = report.layer_frames_completed.saturating_add(1);
                }
            }
            true
        }
        Err(_) => {
            report.invalid_datagrams = report.invalid_datagrams.saturating_add(1);
            session.udp.record_invalid();
            false
        }
    }
}

/// Asks the PC for a layer keyframe after a loss or a decoder (re)start,
/// at most once per [`LAYER_KEYFRAME_REQUEST_INTERVAL`].
fn request_layer_keyframe(
    layer: &mut ActiveLayer,
    config: NetworkWorkerConfig,
    handoff: &TrackingHandoff,
    session: &mut NetworkSession,
) -> Result<(), NetworkWorkerError> {
    if !layer.loss_pending
        || layer
            .last_keyframe_request
            .is_some_and(|at| at.elapsed() < LAYER_KEYFRAME_REQUEST_INTERVAL)
    {
        return Ok(());
    }
    let stream_id = snail_protocol::StreamId::new(layer.stream.stream_id)
        .expect("layer stream IDs are nonzero");
    send_control(
        &mut session.control,
        Envelope {
            version: session.version,
            session_id: session.session_id,
            message: Message::KeyframeRequest(KeyframeRequest {
                sequence: layer.next_keyframe_sequence,
                stream_id,
                reason: KeyframeReason::FrameLoss,
                last_good_frame: layer.last_good_frame,
            }),
        },
        config.handshake_timeout,
        config.poll_interval,
        handoff,
    )?;
    layer.next_keyframe_sequence = layer.next_keyframe_sequence.next();
    layer.last_keyframe_request = Some(Instant::now());
    layer.loss_pending = false;
    Ok(())
}

fn admit_independent_frame(awaiting: &mut bool, flags: FrameFlags) -> bool {
    if flags.contains(FrameFlags::KEYFRAME) {
        *awaiting = false;
        true
    } else {
        !*awaiting
    }
}

fn missing_frame_ids_since(previous_completed: Option<u64>, current: u64) -> u64 {
    previous_completed.map_or(0, |previous| {
        current.saturating_sub(previous.saturating_add(1))
    })
}

fn recovery_drop_count(report: AssemblyReport) -> u64 {
    report
        .incomplete_frames_expired
        .saturating_add(report.incomplete_frames_evicted)
        .saturating_add(report.incomplete_frames_dropped_after_completion)
        .saturating_add(report.late_reference_frames)
}

fn request_recovery_after_drop(
    drops_before: u64,
    continuity_losses: u64,
    config: NetworkWorkerConfig,
    handoff: &TrackingHandoff,
    session: &mut NetworkSession,
    report: &mut NetworkWorkerReport,
    active: &mut ActiveSyntheticStream,
) -> Result<(), NetworkWorkerError> {
    let drops_after = recovery_drop_count(active.assembler.report());
    let new_drops = drops_after
        .saturating_sub(drops_before)
        .saturating_add(continuity_losses);
    let retry_due = active.recovery_outstanding
        && active
            .recovery_requested_at
            .is_some_and(|requested| requested.elapsed() >= RECOVERY_REQUEST_RETRY_INTERVAL);
    if new_drops == 0 && !retry_due {
        return Ok(());
    }
    if active.recovery_outstanding && !retry_due {
        report.keyframe_requests_coalesced =
            report.keyframe_requests_coalesced.saturating_add(new_drops);
        return Ok(());
    }
    if retry_due {
        report.keyframe_request_retries = report.keyframe_request_retries.saturating_add(1);
    }
    send_control(
        &mut session.control,
        Envelope {
            version: session.version,
            session_id: session.session_id,
            message: Message::KeyframeRequest(KeyframeRequest {
                sequence: active.next_recovery_sequence,
                stream_id: active.start.stream_id,
                reason: KeyframeReason::FrameLoss,
                last_good_frame: active.last_good_frame,
            }),
        },
        config.handshake_timeout,
        config.poll_interval,
        handoff,
    )?;
    active.next_recovery_sequence = active.next_recovery_sequence.next();
    let requested_at = Instant::now();
    if !active.recovery_outstanding {
        active.recovery_first_requested_at = Some(requested_at);
    }
    active.recovery_outstanding = true;
    active.recovery_requested_at = Some(requested_at);
    report.keyframe_requests_sent = report.keyframe_requests_sent.saturating_add(1);
    Ok(())
}

fn record_recovery_duration(report: &mut NetworkWorkerReport, elapsed: Duration) {
    let nanos = u64::try_from(elapsed.as_nanos()).unwrap_or(u64::MAX);
    report.recovery_request_to_idr_max_ns = report.recovery_request_to_idr_max_ns.max(nanos);
    let bucket = match nanos {
        0..50_000_000 => 0,
        50_000_000..100_000_000 => 1,
        100_000_000..250_000_000 => 2,
        _ => 3,
    };
    report.recovery_request_to_idr_buckets[bucket] =
        report.recovery_request_to_idr_buckets[bucket].saturating_add(1);
}

fn tracking_packet(
    snapshot: TrackingSnapshot,
    inputs: [Option<ControllerInputSnapshot>; 2],
    sequence: Sequence,
    negotiated_features: CapabilityFlags,
) -> snail_protocol::TrackingPacket {
    let include_inputs = negotiated_features.contains(CapabilityFlags::CONTROLLER_INPUT_SNAPSHOT);
    let drag = snail_core::touch_plus_buttons::SPACE_DRAG_MASK as u32;
    let wire_mask = if negotiated_features.contains(CapabilityFlags::SPACE_DRAG_V1) {
        u32::MAX
    } else {
        !(drag | (drag << snail_core::touch_plus_buttons::TOUCH_SHIFT))
    };
    let controllers = if negotiated_features.contains(CapabilityFlags::PRIMARY_CONTROLLER_POSE) {
        let [left_pose, right_pose] = snapshot.controllers;
        let [left_in, right_in] = inputs;
        [left_pose.zip(Some(left_in)), right_pose.zip(Some(right_in))].map(|pair| {
            pair.map(|(controller, input)| {
                let (buttons, trigger, grip, thumbstick) = if include_inputs {
                    input.map_or((0, 0.0, 0.0, [0.0; 2]), |inp| {
                        (
                            // The synthetic drag bits (MB-2) exist only with
                            // SPACE_DRAG_V1; a PC without it never sees them.
                            inp.to_wire_buttons() & wire_mask,
                            if inp.trigger.is_finite() {
                                inp.trigger.clamp(0.0, 1.0)
                            } else {
                                0.0
                            },
                            if inp.grip.is_finite() {
                                inp.grip.clamp(0.0, 1.0)
                            } else {
                                0.0
                            },
                            [
                                if inp.thumbstick[0].is_finite() {
                                    inp.thumbstick[0].clamp(-1.0, 1.0)
                                } else {
                                    0.0
                                },
                                if inp.thumbstick[1].is_finite() {
                                    inp.thumbstick[1].clamp(-1.0, 1.0)
                                } else {
                                    0.0
                                },
                            ],
                        )
                    })
                } else {
                    (0, 0.0, 0.0, [0.0; 2])
                };
                ControllerState {
                    controller_id: controller.controller_id,
                    tracked_pose: TrackedPose::from(controller.pose),
                    buttons,
                    trigger,
                    grip,
                    thumbstick,
                }
            })
        })
    } else {
        [None, None]
    };
    snail_protocol::TrackingPacket {
        sequence,
        observed_time: snapshot.observed_time,
        pose_time: snapshot.pose_time,
        target_display_time: snapshot.target_display_time,
        reference_space_generation: Some(snapshot.reference_space_generation.get()),
        head: TrackedPose::from(snapshot.head),
        controllers,
    }
}

fn record_generation(
    last_generation: &mut Option<u32>,
    generation: u32,
    report: &mut NetworkWorkerReport,
) -> bool {
    let changed = last_generation.is_some_and(|previous| previous != generation);
    if changed {
        report.tracking_generation_changes = report.tracking_generation_changes.saturating_add(1);
    }
    *last_generation = Some(generation);
    changed
}

fn tracking_deadline(
    snapshot: TrackingSnapshot,
    now: TimestampNs,
    maximum_age: Duration,
) -> Result<Option<TimestampNs>, NetworkWorkerError> {
    if snapshot.observed_time.domain() != ClockDomain::Headset
        || now.domain() != ClockDomain::Headset
    {
        return Err(NetworkWorkerError::InvalidTrackingClock);
    }
    let deadline = snapshot
        .observed_time
        .checked_add(duration_ns(maximum_age)?)
        .ok_or(NetworkWorkerError::TrackingDeadlineOverflow)?;
    Ok((now <= deadline).then_some(deadline))
}

#[allow(clippy::too_many_arguments)]
fn send_realtime(
    session: &mut NetworkSession,
    target: SocketAddr,
    now: TimestampNs,
    channel: Channel,
    sequence: Sequence,
    message: Message<'_>,
    deadline: Option<TimestampNs>,
) -> Result<SendOutcome, NetworkWorkerError> {
    let mut bytes = [0_u8; DATAGRAM_LIMIT];
    let written = encode_message(
        &Envelope {
            version: session.version,
            session_id: session.session_id,
            message,
        },
        &mut bytes,
    )?;
    Ok(session.udp.try_send_to(
        RealtimePacket {
            channel,
            session_id: session.session_id,
            sequence: sequence.get(),
            frame_id: None,
            deadline,
            bytes: &bytes[..written],
        },
        target,
        now,
    )?)
}

fn send_control(
    control: &mut TcpControlStream,
    envelope: Envelope<'_>,
    timeout: Duration,
    poll_interval: Duration,
    handoff: &TrackingHandoff,
) -> Result<(), NetworkWorkerError> {
    let mut bytes = [0_u8; CONTROL_FRAME_LIMIT];
    let written = encode_message(&envelope, &mut bytes)?;
    let started = Instant::now();
    let mut outcome = control.try_send(&bytes[..written])?;
    while outcome == ControlSendOutcome::Pending {
        if handoff.should_stop() {
            return Err(NetworkWorkerError::Stopped);
        }
        if started.elapsed() >= timeout {
            return Err(NetworkWorkerError::HandshakeTimeout);
        }
        thread::sleep(poll_interval);
        outcome = control.poll_flush()?;
    }
    Ok(())
}

fn try_send_disconnect(
    session: &mut NetworkSession,
    poll_interval: Duration,
) -> Result<(), NetworkWorkerError> {
    let mut bytes = [0_u8; CONTROL_FRAME_LIMIT];
    let written = encode_message(
        &Envelope {
            version: session.version,
            session_id: session.session_id,
            message: Message::Disconnect(Disconnect {
                sequence: Sequence::new(1),
                reason: DisconnectReason::Requested,
            }),
        },
        &mut bytes,
    )?;
    let started = Instant::now();
    let mut outcome = session.control.try_send(&bytes[..written])?;
    while outcome == ControlSendOutcome::Pending && started.elapsed() < Duration::from_millis(50) {
        thread::sleep(poll_interval);
        outcome = session.control.poll_flush()?;
    }
    Ok(())
}

/// RFC-0007 §2.2: `SswTelemetry` goes out at 1 Hz.
const SSW_TELEMETRY_INTERVAL: Duration = Duration::from_secs(1);
/// One SSW log line every this many telemetry ticks.
const SSW_LOG_EVERY_TICKS: u64 = 10;

fn quest_capabilities() -> EndpointCapabilities {
    EndpointCapabilities {
        limits: Capabilities::new(64, 64, 120_000, 1_000_000)
            .expect("Quest debug capability constants are nonzero"),
        codecs: CodecSet::EMPTY.with(CodecId::SYNTHETIC_LAB),
        features: CapabilityFlags::HEAD_POSE.union(CapabilityFlags::PRIMARY_CONTROLLER_POSE),
    }
}

fn capabilities_for(config: NetworkWorkerConfig) -> EndpointCapabilities {
    capabilities_for_refresh(config, 0)
}

fn capabilities_for_refresh(
    config: NetworkWorkerConfig,
    headset_refresh_millihz: u32,
) -> EndpointCapabilities {
    if !config.avc_fixture_sink {
        return quest_capabilities();
    }
    let max_refresh_millihz = if (45_000..=144_000).contains(&headset_refresh_millihz) {
        headset_refresh_millihz
    } else {
        120_000
    };
    let limits = if config.pcvr_avc_sbs {
        Capabilities::new(
            crate::image_layout::MAX_NATIVE_EXTENT_WIDTH,
            crate::image_layout::MAX_NATIVE_EXTENT_HEIGHT,
            max_refresh_millihz,
            100_000_000,
        )
    } else if config.avc_native_sink {
        Capabilities::new(1_280, 720, max_refresh_millihz, 10_000_000)
    } else {
        Capabilities::new(320, 180, 30_000, 1_000_000)
    }
    .expect("AVC capability constants are nonzero");
    let features = if config.pcvr_avc_sbs {
        let mut features = quest_capabilities()
            .features
            .union(CapabilityFlags::CONTROLLER_INPUT_SNAPSHOT)
            .union(CapabilityFlags::COMPACT_VIDEO_FEC)
            .union(CapabilityFlags::INTERLEAVED_VIDEO_FEC)
            .union(CapabilityFlags::SETTINGS_V1)
            .union(CapabilityFlags::DESKTOP_V1)
            .union(CapabilityFlags::POINTER_V1)
            .union(CapabilityFlags::AUDIO_V1)
            .union(CapabilityFlags::MIC_V1)
            .union(CapabilityFlags::DESKTOP_OVERLAY_V1)
            .union(CapabilityFlags::KEYBOARD_V1)
            .union(CapabilityFlags::SSW_V1)
            .union(CapabilityFlags::STREAMERS_V1)
            .union(CapabilityFlags::SPACE_DRAG_V1);
        if config.desktop_layer_supported {
            features = features.union(CapabilityFlags::DESKTOP_LAYER_V1);
        }
        features
    } else if config.avc_native_sink {
        quest_capabilities()
            .features
            .union(CapabilityFlags::COMPACT_VIDEO_FEC)
            .union(CapabilityFlags::INTERLEAVED_VIDEO_FEC)
    } else {
        quest_capabilities().features
    };
    let codecs = if config.pcvr_avc_sbs || config.avc_native_sink {
        CodecSet::EMPTY.with(CodecId::HEVC).with(CodecId::AVC)
    } else {
        CodecSet::EMPTY.with(CodecId::AVC)
    };
    EndpointCapabilities {
        limits,
        codecs,
        features,
    }
}

fn read_clock<F>(clock: &F) -> Result<TimestampNs, NetworkWorkerError>
where
    F: Fn() -> Result<TimestampNs, String>,
{
    let value = clock().map_err(NetworkWorkerError::Clock)?;
    if value.domain() != ClockDomain::Headset {
        return Err(NetworkWorkerError::InvalidTrackingClock);
    }
    Ok(value)
}

fn duration_ns(value: Duration) -> Result<DurationNs, NetworkWorkerError> {
    let nanos = u64::try_from(value.as_nanos())
        .map_err(|_| NetworkWorkerError::InvalidConfiguration("duration_overflow"))?;
    Ok(DurationNs::new(nanos))
}

fn elapsed_ns(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX)
}

/// Parses a bounded explicit debug configuration with no compiled LAN default.
pub(crate) fn parse_debug_endpoints(
    input: &str,
) -> Result<NetworkWorkerConfig, NetworkWorkerError> {
    if input.len() > usize::try_from(MAX_DEBUG_CONFIG_BYTES).unwrap_or(usize::MAX) {
        return Err(NetworkWorkerError::DebugConfigurationTooLarge);
    }
    let mut control = None;
    let mut realtime = None;
    let mut video = None;
    let mut optics = None;
    for line in input.lines().map(str::trim).filter(|line| !line.is_empty()) {
        if let Some(value) = line.strip_prefix("control=") {
            if control.replace(value.parse()?).is_some() {
                return Err(NetworkWorkerError::DuplicateDebugEndpoint("control"));
            }
        } else if let Some(value) = line.strip_prefix("realtime=") {
            if realtime.replace(value.parse()?).is_some() {
                return Err(NetworkWorkerError::DuplicateDebugEndpoint("realtime"));
            }
        } else if let Some(value) = line.strip_prefix("video=") {
            if !matches!(
                value,
                "avc-fixture-sink" | "avc-native-sink" | "pcvr-avc-sbs"
            ) || video.replace(value).is_some()
            {
                return Err(NetworkWorkerError::InvalidDebugConfigurationLine);
            }
        } else if let Some(value) = line.strip_prefix("optics=") {
            if !matches!(value, "nominal" | "headset") || optics.replace(value).is_some() {
                return Err(NetworkWorkerError::InvalidDebugConfigurationLine);
            }
        } else {
            return Err(NetworkWorkerError::InvalidDebugConfigurationLine);
        }
    }
    endpoint_profile(
        control.ok_or(NetworkWorkerError::MissingDebugEndpoint("control"))?,
        realtime.ok_or(NetworkWorkerError::MissingDebugEndpoint("realtime"))?,
        video,
        optics == Some("headset"),
    )
}

/// Builds the worker configuration for explicit endpoints and a named video
/// profile (`None`, `avc-fixture-sink`, `avc-native-sink` or `pcvr-avc-sbs`).
/// Shared by the legacy endpoints file and `snailxr_settings.conf`.
pub(crate) fn endpoint_profile(
    control: SocketAddr,
    realtime: SocketAddr,
    video: Option<&str>,
    headset_optics: bool,
) -> Result<NetworkWorkerConfig, NetworkWorkerError> {
    if !matches!(
        video,
        None | Some("avc-fixture-sink" | "avc-native-sink" | "pcvr-avc-sbs")
    ) {
        return Err(NetworkWorkerError::InvalidDebugConfigurationLine);
    }
    let config = video_profile(
        NetworkWorkerConfig::m6_debug(control, realtime),
        video,
        headset_optics,
    );
    config.validate()
}

/// Worker configuration of a video profile without endpoints, for a worker
/// that follows a [`ServerTargetHandle`] (the app since UX-9).
pub(crate) fn product_profile(
    video: Option<&str>,
    headset_optics: bool,
) -> Result<NetworkWorkerConfig, NetworkWorkerError> {
    if !matches!(
        video,
        None | Some("avc-fixture-sink" | "avc-native-sink" | "pcvr-avc-sbs")
    ) {
        return Err(NetworkWorkerError::InvalidDebugConfigurationLine);
    }
    let unspecified = SocketAddr::from(([0, 0, 0, 0], 0));
    video_profile(
        NetworkWorkerConfig::m6_debug(unspecified, unspecified),
        video,
        headset_optics,
    )
    .validate_profile()
}

fn video_profile(
    mut config: NetworkWorkerConfig,
    video: Option<&str>,
    headset_optics: bool,
) -> NetworkWorkerConfig {
    config.avc_fixture_sink = video.is_some();
    config.avc_native_sink = matches!(video, Some("avc-native-sink" | "pcvr-avc-sbs"));
    config.pcvr_avc_sbs = video == Some("pcvr-avc-sbs");
    config.headset_optics = headset_optics;
    if config.pcvr_avc_sbs {
        // Controlled CAL-5 experiment: reduce intentional UDP response wait.
        // Keep the 4 Hz probe cadence, bounds, backoff and mono defaults intact.
        // This positive condition-variable timeout trades more CPU wakeups for
        // earlier T4 receipt; it does not rewrite any clock/deadline or spin.
        config.poll_interval = Duration::from_micros(250);
    }
    config
}

/// Explicit configuration, protocol, transport, or bounded-shutdown failure.
#[derive(Debug)]
pub(crate) enum NetworkWorkerError {
    #[cfg(target_os = "android")]
    Decoder(String),
    InvalidConfiguration(&'static str),
    DebugConfigurationTooLarge,
    DuplicateDebugEndpoint(&'static str),
    MissingDebugEndpoint(&'static str),
    InvalidDebugConfigurationLine,
    InvalidServerHello,
    /// The server closed the control stream before `ServerHello`.
    HandshakeClosedByPeer,
    MissingServerTrackingCapability,
    HandshakeTimeout,
    InvalidTrackingClock,
    TrackingDeadlineOverflow,
    PeerDisconnected,
    PeerTimedOut,
    ShutdownTimeout,
    WorkerPanicked,
    Stopped,
    Clock(String),
    Spawn(io::Error),
    Io(io::Error),
    Address(std::net::AddrParseError),
    Encode(snail_protocol::EncodeError),
    Decode(snail_protocol::DecodeError),
    Transport(snail_transport::TransportError),
    Assembly(crate::video::AssemblyError),
}

impl fmt::Display for NetworkWorkerError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            #[cfg(target_os = "android")]
            Self::Decoder(error) => write!(formatter, "AVC sink: {error}"),
            Self::InvalidConfiguration(name) => write!(formatter, "invalid {name}"),
            Self::DebugConfigurationTooLarge => {
                formatter.write_str("debug configuration exceeds 512 bytes")
            }
            Self::DuplicateDebugEndpoint(name) => {
                write!(formatter, "duplicate {name} debug endpoint")
            }
            Self::MissingDebugEndpoint(name) => write!(formatter, "missing {name} debug endpoint"),
            Self::InvalidDebugConfigurationLine => {
                formatter.write_str("invalid debug endpoint configuration line")
            }
            Self::InvalidServerHello => formatter.write_str("invalid M6 ServerHello"),
            Self::HandshakeClosedByPeer => {
                formatter.write_str("server closed the handshake (protocol version not accepted?)")
            }
            Self::MissingServerTrackingCapability => {
                formatter.write_str("server did not negotiate head tracking")
            }
            Self::HandshakeTimeout => formatter.write_str("M6 handshake timed out"),
            Self::InvalidTrackingClock => {
                formatter.write_str("tracking timestamp is not in the headset clock")
            }
            Self::TrackingDeadlineOverflow => formatter.write_str("tracking deadline overflowed"),
            Self::PeerDisconnected => formatter.write_str("M6 peer disconnected"),
            Self::PeerTimedOut => formatter.write_str("M6 peer liveness timed out"),
            Self::ShutdownTimeout => formatter.write_str("M6 worker shutdown timed out"),
            Self::WorkerPanicked => formatter.write_str("M6 worker panicked"),
            Self::Stopped => formatter.write_str("M6 worker was stopped"),
            Self::Clock(error) => write!(formatter, "headset clock failed: {error}"),
            Self::Spawn(error) | Self::Io(error) => error.fmt(formatter),
            Self::Address(error) => error.fmt(formatter),
            Self::Encode(error) => error.fmt(formatter),
            Self::Decode(error) => error.fmt(formatter),
            Self::Transport(error) => error.fmt(formatter),
            Self::Assembly(error) => error.fmt(formatter),
        }
    }
}

impl std::error::Error for NetworkWorkerError {}

impl From<io::Error> for NetworkWorkerError {
    fn from(value: io::Error) -> Self {
        Self::Io(value)
    }
}

impl From<std::net::AddrParseError> for NetworkWorkerError {
    fn from(value: std::net::AddrParseError) -> Self {
        Self::Address(value)
    }
}

impl From<snail_protocol::EncodeError> for NetworkWorkerError {
    fn from(value: snail_protocol::EncodeError) -> Self {
        Self::Encode(value)
    }
}

impl From<snail_protocol::DecodeError> for NetworkWorkerError {
    fn from(value: snail_protocol::DecodeError) -> Self {
        Self::Decode(value)
    }
}

impl From<snail_transport::TransportError> for NetworkWorkerError {
    fn from(value: snail_transport::TransportError) -> Self {
        Self::Transport(value)
    }
}

impl From<crate::video::AssemblyError> for NetworkWorkerError {
    fn from(value: crate::video::AssemblyError) -> Self {
        Self::Assembly(value)
    }
}

#[cfg(test)]
mod tests {
    use std::net::{TcpListener, TcpStream, UdpSocket};
    use std::sync::atomic::{AtomicU64, Ordering};

    use snail_core::{
        ControllerPoseSample, Pose, PoseSample, PoseValidity, ReferenceSpaceGeneration,
    };
    use snail_protocol::{ClockSyncResponse, ServerHello};

    use super::*;

    const IMMERSIVE: snail_protocol::StreamContent = snail_protocol::StreamContent::Immersive;

    #[test]
    fn recovery_completion_duration_buckets_are_bounded_and_disjoint() {
        let mut report = NetworkWorkerReport::default();
        for millis in [0, 49, 50, 99, 100, 249, 250] {
            record_recovery_duration(&mut report, Duration::from_millis(millis));
        }
        assert_eq!(report.recovery_request_to_idr_buckets, [2, 2, 2, 1]);
        assert_eq!(report.recovery_request_to_idr_max_ns, 250_000_000);
    }

    #[test]
    fn reference_gate_waits_for_independent_frame_then_allows_dependents() {
        let mut awaiting = true;
        assert!(!admit_independent_frame(
            &mut awaiting,
            FrameFlags::REFERENCE_FRAME
        ));
        assert!(awaiting);
        assert!(!admit_independent_frame(
            &mut awaiting,
            FrameFlags::DISCARDABLE
        ));
        assert!(admit_independent_frame(
            &mut awaiting,
            FrameFlags::KEYFRAME.union(FrameFlags::REFERENCE_FRAME)
        ));
        assert!(!awaiting);
        assert!(admit_independent_frame(
            &mut awaiting,
            FrameFlags::REFERENCE_FRAME
        ));
        awaiting = true;
        assert!(!admit_independent_frame(
            &mut awaiting,
            FrameFlags::REFERENCE_FRAME
        ));
    }

    #[test]
    fn completed_frame_id_gap_is_bounded_and_does_not_infer_first_frame() {
        assert_eq!(missing_frame_ids_since(None, 7), 0);
        assert_eq!(missing_frame_ids_since(Some(4), 5), 0);
        assert_eq!(missing_frame_ids_since(Some(4), 6), 1);
        assert_eq!(missing_frame_ids_since(Some(4), 8), 3);
        assert_eq!(missing_frame_ids_since(Some(u64::MAX), u64::MAX), 0);
    }

    fn snapshot(observed: u64, generation: u32) -> TrackingSnapshot {
        TrackingSnapshot {
            observed_time: TimestampNs::new(ClockDomain::Headset, observed),
            pose_time: TimestampNs::new(ClockDomain::Headset, observed + 1),
            target_display_time: TimestampNs::new(ClockDomain::Headset, observed + 2),
            reference_space_generation: ReferenceSpaceGeneration::new(generation)
                .expect("test generation is nonzero"),
            head: PoseSample {
                pose: Pose::IDENTITY,
                validity: PoseValidity::INVALID,
                predicted: true,
            },
            controllers: [
                Some(ControllerPoseSample {
                    controller_id: snail_core::ControllerId::LEFT,
                    pose: PoseSample {
                        pose: Pose::IDENTITY,
                        validity: PoseValidity::INVALID,
                        predicted: true,
                    },
                }),
                None,
            ],
        }
    }

    #[test]
    fn frame_loss_sends_one_coalesced_keyframe_request() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("localhost TCP binds");
        let client = TcpStream::connect(listener.local_addr().unwrap()).expect("client connects");
        let (server, _) = listener.accept().expect("server accepts");
        let mut server_control = TcpControlStream::from_stream(server, CONTROL_FRAME_LIMIT)
            .expect("server control wraps");
        let mut session = NetworkSession {
            version: current_version(),
            control: TcpControlStream::from_stream(client, CONTROL_FRAME_LIMIT)
                .expect("client control wraps"),
            udp: UdpTransport::bind("127.0.0.1:0".parse().unwrap(), DATAGRAM_LIMIT)
                .expect("UDP binds"),
            session_id: SessionId::new(88),
            negotiated_features: CapabilityFlags::HEAD_POSE,
            negotiated_codecs: CodecSet::EMPTY.with(CodecId::SYNTHETIC_LAB),
        };
        let stream_id = snail_protocol::StreamId::new(9).unwrap();
        let start = StreamStart {
            sequence: Sequence::new(1),
            stream_id,
            config_revision: 1,
            initial_frame_id: FrameId::new(1),
            configuration: snail_protocol::StreamProtocolConfiguration {
                stream: snail_core::StreamConfiguration::new(64, 64, 90_000, 1_000_000).unwrap(),
                codec: CodecId::SYNTHETIC_LAB,
                view_layout: ViewLayout::Mono,
            },
            content: snail_protocol::StreamContent::Immersive,
        };
        let mut assembler = SyntheticAssembler::new(AssemblerConfig {
            maximum_frame_bytes: crate::video::SYNTHETIC_FRAME_BYTES,
            exact_frame_bytes: Some(crate::video::SYNTHETIC_FRAME_BYTES),
            stream_id,
            config_revision: 1,
            initial_frame_id: FrameId::new(1),
            maximum_incomplete_age: DurationNs::new(50_000_000),
            presentation_safety_margin: DurationNs::new(2_000_000),
        })
        .unwrap();
        let fragment_bytes = crate::video::LEGACY_FRAGMENT_DATA_BYTES;
        let packet_count = crate::video::SYNTHETIC_FRAME_BYTES.div_ceil(fragment_bytes);
        let push_fragment = |assembler: &mut SyntheticAssembler,
                             frame_id: FrameId,
                             packet_index: usize,
                             flags: FrameFlags| {
            let offset = packet_index * fragment_bytes;
            let length = fragment_bytes.min(crate::video::SYNTHETIC_FRAME_BYTES - offset);
            let payload = vec![packet_index as u8; length];
            assembler
                .push(
                    snail_protocol::VideoPacket {
                        sequence: Sequence::new(
                            ((frame_id.get() - 1) * packet_count as u64 + packet_index as u64)
                                as u32,
                        ),
                        stream_id,
                        metadata: snail_protocol::FrameMetadata {
                            frame_id,
                            config_revision: 1,
                            source_time: TimestampNs::new(ClockDomain::Pc, frame_id.get()),
                            target_display_time: TimestampNs::new(
                                ClockDomain::Headset,
                                10_000_000_000,
                            ),
                            render_pose_time: TimestampNs::new(ClockDomain::Headset, 1),
                            render_pose: Pose::IDENTITY,
                            reference_space_generation: 1,
                            flags,
                        },
                        packet_index: packet_index as u16,
                        packet_count: packet_count as u16,
                        fragment_offset: offset as u32,
                        encoded_frame_len: crate::video::SYNTHETIC_FRAME_BYTES as u32,
                        payload: &payload,
                    },
                    TimestampNs::new(ClockDomain::Headset, 2),
                )
                .expect("fragment is accepted")
        };
        let _ = push_fragment(&mut assembler, FrameId::new(1), 0, FrameFlags::DISCARDABLE);
        for packet_index in 0..packet_count {
            let _ = push_fragment(
                &mut assembler,
                FrameId::new(2),
                packet_index,
                FrameFlags::DISCARDABLE,
            );
        }
        assert_eq!(
            assembler
                .report()
                .incomplete_frames_dropped_after_completion,
            1
        );
        let mut active = ActiveSyntheticStream {
            start,
            assembler,
            recovery_outstanding: false,
            recovery_requested_at: None,
            recovery_first_requested_at: None,
            last_good_frame: FrameId::new(2),
            awaiting_independent_frame: false,
            next_recovery_sequence: Sequence::new(2),
            packet_tracker: VideoPacketTracker::default(),
            next_feedback_sequence: Sequence::new(0),
            next_telemetry_sequence: Sequence::new(0),
        };
        let handoff = TrackingHandoff::new();
        let config = NetworkWorkerConfig::m6_debug(
            "127.0.0.1:3000".parse().unwrap(),
            "127.0.0.1:3001".parse().unwrap(),
        );
        let mut report = NetworkWorkerReport::default();
        request_recovery_after_drop(
            0,
            0,
            config,
            &handoff,
            &mut session,
            &mut report,
            &mut active,
        )
        .expect("recovery request sends");
        let request = receive_test_control(&mut server_control);
        assert!(matches!(
            request.message,
            Message::KeyframeRequest(KeyframeRequest {
                stream_id: requested_stream,
                reason: KeyframeReason::FrameLoss,
                last_good_frame,
                ..
            }) if requested_stream == stream_id && last_good_frame == FrameId::new(2)
        ));
        request_recovery_after_drop(
            0,
            0,
            config,
            &handoff,
            &mut session,
            &mut report,
            &mut active,
        )
        .expect("additional loss is coalesced");
        assert_eq!(report.keyframe_requests_sent, 1);
        assert_eq!(report.keyframe_requests_coalesced, 1);
        let first_requested_at = active.recovery_first_requested_at;
        active.recovery_requested_at = Some(Instant::now() - RECOVERY_REQUEST_RETRY_INTERVAL);
        request_recovery_after_drop(
            1,
            0,
            config,
            &handoff,
            &mut session,
            &mut report,
            &mut active,
        )
        .expect("timed out recovery request retries");
        let retry = receive_test_control(&mut server_control);
        assert!(matches!(retry.message, Message::KeyframeRequest(_)));
        assert_eq!(report.keyframe_requests_sent, 2);
        assert_eq!(report.keyframe_request_retries, 1);
        assert_eq!(active.recovery_first_requested_at, first_requested_at);
        active.recovery_outstanding = false;
        active.recovery_requested_at = None;
        active.recovery_first_requested_at = None;
        let drops_before = recovery_drop_count(active.assembler.report());
        request_recovery_after_drop(
            drops_before,
            1,
            config,
            &handoff,
            &mut session,
            &mut report,
            &mut active,
        )
        .expect("complete frame-ID gap requests recovery without an assembler drop");
        assert!(matches!(
            receive_test_control(&mut server_control).message,
            Message::KeyframeRequest(_)
        ));
        assert_eq!(report.keyframe_requests_sent, 3);
    }

    #[test]
    fn debug_endpoint_configuration_is_explicit_and_bounded() {
        let parsed = parse_debug_endpoints("control=127.0.0.1:3000\nrealtime=127.0.0.1:3001\n")
            .expect("two explicit endpoints are valid");
        assert_eq!(parsed.control_address, "127.0.0.1:3000".parse().unwrap());
        assert_eq!(parsed.realtime_address, "127.0.0.1:3001".parse().unwrap());
        assert!(!parsed.avc_fixture_sink);
        let avc = parse_debug_endpoints(
            "control=127.0.0.1:3000\nrealtime=127.0.0.1:3001\nvideo=avc-fixture-sink",
        )
        .unwrap();
        assert!(avc.avc_fixture_sink);
        assert!(!avc.avc_native_sink);
        let native = parse_debug_endpoints(
            "control=127.0.0.1:3000\nrealtime=127.0.0.1:3001\nvideo=avc-native-sink",
        )
        .unwrap();
        assert!(native.avc_fixture_sink && native.avc_native_sink);
        let mut invalid_native = parsed;
        invalid_native.avc_native_sink = true;
        assert!(invalid_native.validate().is_err());
        assert!(super::capabilities_for(avc).codecs.contains(CodecId::AVC));
        assert!(!super::capabilities_for(avc)
            .codecs
            .contains(CodecId::SYNTHETIC_LAB));
        let pcvr = parse_debug_endpoints(
            "control=127.0.0.1:3000\nrealtime=127.0.0.1:3001\nvideo=pcvr-avc-sbs",
        )
        .unwrap();
        for (eye_w, eye_h, hz, bitrate) in [
            (1_600, 1_792, 90_000, 65_000_000),
            (1_832, 1_920, 72_000, 80_000_000),
        ] {
            let stream = snail_core::StreamConfiguration::new(eye_w * 2, eye_h, hz, bitrate)
                .expect("valid stream cfg");
            assert!(pcvr.accepts_video(
                snail_protocol::StreamProtocolConfiguration {
                    stream,
                    codec: CodecId::AVC,
                    view_layout: ViewLayout::StereoSideBySide,
                },
                IMMERSIVE
            ));
        }
        assert!(parse_debug_endpoints("control=127.0.0.1:3000\nrealtime=127.0.0.1:3001\nvideo=avc-fixture-sink\nvideo=avc-fixture-sink").is_err());
        assert!(parse_debug_endpoints(
            "control=127.0.0.1:3000\nrealtime=127.0.0.1:3001\nvideo=hevc"
        )
        .is_err());
        assert!(parse_debug_endpoints("control=127.0.0.1:3000").is_err());
        assert!(parse_debug_endpoints(&"x".repeat(513)).is_err());
        assert!(parse_debug_endpoints("control=0.0.0.0:3000\nrealtime=127.0.0.1:3001").is_err());
    }

    #[test]
    fn tracking_packet_sends_the_space_drag_bits_only_when_negotiated() {
        use snail_core::touch_plus_buttons::{SPACE_DRAG_HOLD, SPACE_DRAG_RESET, X};
        let inputs = [
            Some(ControllerInputSnapshot {
                buttons_pressed: (X | SPACE_DRAG_HOLD | SPACE_DRAG_RESET) as u16,
                buttons_touched: (X | SPACE_DRAG_HOLD | SPACE_DRAG_RESET) as u16,
                ..ControllerInputSnapshot::ZERO
            }),
            None,
        ];
        let base = CapabilityFlags::HEAD_POSE
            .union(CapabilityFlags::PRIMARY_CONTROLLER_POSE)
            .union(CapabilityFlags::CONTROLLER_INPUT_SNAPSHOT);
        let buttons = |features| {
            let packet = tracking_packet(snapshot(10, 1), inputs, Sequence::new(1), features);
            let left = packet.controllers[0].expect("left controller present");
            snail_core::touch_plus_buttons::unpack_wire_buttons(left.buttons)
        };
        assert_eq!(buttons(base), (X, X));
        assert_eq!(
            buttons(base.union(CapabilityFlags::SPACE_DRAG_V1)),
            (
                X | SPACE_DRAG_HOLD | SPACE_DRAG_RESET,
                X | SPACE_DRAG_HOLD | SPACE_DRAG_RESET
            )
        );
    }

    #[test]
    fn tracking_packet_populates_controller_state_and_haptic_handoff_is_bounded() {
        let mut inputs = [None, None];
        inputs[0] = Some(ControllerInputSnapshot {
            buttons_pressed: snail_core::touch_plus_buttons::X as u16,
            buttons_touched: snail_core::touch_plus_buttons::THUMBREST as u16,
            trigger: 0.75,
            grip: 0.5,
            thumbstick: [-0.25, 0.85],
        });
        let snap = snapshot(10, 1);
        let packet_with = tracking_packet(
            snap,
            inputs,
            Sequence::new(1),
            CapabilityFlags::HEAD_POSE
                .union(CapabilityFlags::PRIMARY_CONTROLLER_POSE)
                .union(CapabilityFlags::CONTROLLER_INPUT_SNAPSHOT),
        );
        let left = packet_with.controllers[0].expect("left controller present");
        let (pressed, touched) = snail_core::touch_plus_buttons::unpack_wire_buttons(left.buttons);
        assert_eq!(pressed, snail_core::touch_plus_buttons::X);
        assert_eq!(
            touched,
            snail_core::touch_plus_buttons::X | snail_core::touch_plus_buttons::THUMBREST
        );
        assert!((left.trigger - 0.75).abs() < 1e-6);
        assert!((left.grip - 0.5).abs() < 1e-6);
        assert_eq!(left.thumbstick, [-0.25, 0.85]);

        let packet_without = tracking_packet(
            snap,
            inputs,
            Sequence::new(2),
            CapabilityFlags::HEAD_POSE.union(CapabilityFlags::PRIMARY_CONTROLLER_POSE),
        );
        let left_no_input = packet_without.controllers[0].expect("pose still sent");
        assert_eq!(left_no_input.buttons, 0);
        assert_eq!(left_no_input.trigger, 0.0);

        let haptics = HapticHandoff::default();
        for idx in 0..(super::MAX_PENDING_HAPTICS + 4) {
            assert!(haptics.try_push(HapticPulse {
                controller_id: snail_core::ControllerId::LEFT,
                duration_ns: idx as u64,
                frequency_hz: 160.0,
                amplitude: 0.5,
            }));
        }
        let first = haptics.try_pop().unwrap();
        assert_eq!(first.duration_ns, 4);
    }

    #[test]
    fn one_slot_replaces_stale_state_and_counts_contention() {
        let handoff = TrackingHandoff::new();
        assert_eq!(
            handoff.try_publish(snapshot(1, 1)),
            HandoffPublication::Published
        );
        assert_eq!(
            handoff.try_publish(snapshot(2, 1)),
            HandoffPublication::Replaced
        );
        assert_eq!(handoff.take(), Some(snapshot(2, 1)));

        let guard = handoff.shared.slot.lock().unwrap();
        assert_eq!(
            handoff.try_publish(snapshot(3, 1)),
            HandoffPublication::DroppedContention
        );
        drop(guard);
        assert_eq!(
            handoff.report(),
            HandoffReport {
                published: 2,
                replaced: 1,
                contention_drops: 1,
                taken: 1,
            }
        );
    }

    #[test]
    fn complete_video_handoff_replaces_and_consumes_without_waiting() {
        let handoff = VideoHandoff::new();
        let frame = |id| CompleteSyntheticFrame {
            metadata: snail_protocol::FrameMetadata {
                frame_id: snail_core::FrameId::new(id),
                config_revision: 1,
                source_time: TimestampNs::new(ClockDomain::Pc, id),
                target_display_time: TimestampNs::new(ClockDomain::Headset, 100 + id),
                render_pose_time: TimestampNs::new(ClockDomain::Headset, 90 + id),
                render_pose: Pose::IDENTITY,
                reference_space_generation: 1,
                flags: snail_protocol::FrameFlags::DISCARDABLE,
            },
            bytes: vec![id as u8; crate::video::SYNTHETIC_FRAME_BYTES].into_boxed_slice(),
        };
        handoff.try_publish(frame(1));
        handoff.try_publish(frame(2));
        assert_eq!(handoff.try_take().unwrap().metadata.frame_id.get(), 2);
        assert!(handoff.try_take().is_none());
        let report = handoff.report();
        assert_eq!(report.published, 2);
        assert_eq!(report.replaced, 1);
        assert_eq!(report.taken, 1);
        assert!(!report.retained);

        handoff.try_publish(frame(3));
        let guard = handoff.shared.slot.lock().unwrap();
        handoff.end_generation();
        drop(guard);
        assert!(handoff.try_take().is_none());
        assert_eq!(handoff.report().generation_clears, 1);
    }

    #[test]
    fn presentation_selection_enforces_active_generation_deadline_and_contention() {
        let handoff = VideoHandoff::new();
        assert_eq!(
            handoff.select_for_presentation(TimestampNs::new(ClockDomain::Headset, 1)),
            VideoPresentationSelection::Local
        );
        handoff.begin_generation();
        assert_eq!(
            handoff.select_for_presentation(TimestampNs::new(ClockDomain::Headset, 1)),
            VideoPresentationSelection::ReuseRemote
        );
        let frame = |id, target| CompleteSyntheticFrame {
            metadata: snail_protocol::FrameMetadata {
                frame_id: snail_core::FrameId::new(id),
                config_revision: 1,
                source_time: TimestampNs::new(ClockDomain::Pc, id),
                target_display_time: TimestampNs::new(ClockDomain::Headset, target),
                render_pose_time: TimestampNs::new(ClockDomain::Headset, target),
                render_pose: Pose::IDENTITY,
                reference_space_generation: 1,
                flags: snail_protocol::FrameFlags::DISCARDABLE,
            },
            bytes: vec![0; crate::video::SYNTHETIC_FRAME_BYTES].into_boxed_slice(),
        };
        handoff.try_publish(frame(1, 100));
        assert_eq!(
            handoff.select_for_presentation(TimestampNs::new(ClockDomain::Headset, 99)),
            VideoPresentationSelection::Remote {
                frame_id: snail_core::FrameId::new(1),
                source_time: TimestampNs::new(ClockDomain::Pc, 1),
            }
        );
        handoff.try_publish(frame(2, 100));
        assert_eq!(
            handoff.select_for_presentation(TimestampNs::new(ClockDomain::Headset, 101)),
            VideoPresentationSelection::ReuseRemote
        );
        let guard = handoff.shared.slot.lock().unwrap();
        assert_eq!(
            handoff.select_for_presentation(TimestampNs::new(ClockDomain::Headset, 101)),
            VideoPresentationSelection::ReuseRemote
        );
        drop(guard);
        handoff.end_generation();
        assert_eq!(
            handoff.select_for_presentation(TimestampNs::new(ClockDomain::Headset, 101)),
            VideoPresentationSelection::Local
        );
        let report = handoff.report();
        assert_eq!(report.presentation_selected, 1);
        assert_eq!(report.presentation_late_drops, 1);
        assert_eq!(report.presentation_contention, 1);
    }

    #[test]
    fn expiry_and_generation_accounting_are_explicit() {
        let sample = snapshot(1_000_000, 1);
        assert!(tracking_deadline(
            sample,
            TimestampNs::new(ClockDomain::Headset, 26_000_000),
            Duration::from_millis(25),
        )
        .unwrap()
        .is_some());
        assert!(tracking_deadline(
            sample,
            TimestampNs::new(ClockDomain::Headset, 26_000_001),
            Duration::from_millis(25),
        )
        .unwrap()
        .is_none());

        let mut report = NetworkWorkerReport::default();
        report.record_session();
        report.record_session();
        report.record_tracking_send(SendOutcome::WouldBlock);
        report.record_tracking_send(SendOutcome::DroppedExpired);
        let mut generation = None;
        assert!(!record_generation(&mut generation, 1, &mut report));
        assert!(!record_generation(&mut generation, 1, &mut report));
        assert!(record_generation(&mut generation, 2, &mut report));
        assert_eq!(report.sessions_established, 2);
        assert_eq!(report.reconnects, 1);
        assert_eq!(report.tracking_would_block, 1);
        assert_eq!(report.tracking_expired, 1);
        assert_eq!(report.tracking_generation_changes, 1);
    }

    #[test]
    fn worker_shutdown_is_bounded_while_disconnected() {
        let config = NetworkWorkerConfig {
            connect_timeout: Duration::from_millis(10),
            reconnect_backoff: Duration::from_secs(30),
            ..NetworkWorkerConfig::m6_debug(
                "127.0.0.1:9".parse().unwrap(),
                "127.0.0.1:10".parse().unwrap(),
            )
        };
        let ticks = Arc::new(AtomicU64::new(1));
        let clock_ticks = Arc::clone(&ticks);
        let worker = spawn_network_worker(config, move || {
            Ok(TimestampNs::new(
                ClockDomain::Headset,
                clock_ticks.fetch_add(1, Ordering::Relaxed),
            ))
        })
        .expect("worker starts");
        let handoff = worker.handoff();
        assert_eq!(
            handoff.try_publish(snapshot(1, 1)),
            HandoffPublication::Published
        );
        let report = worker
            .shutdown(Duration::from_secs(1))
            .expect("stop wakes reconnect wait and joins");
        assert!(report.shutdown_elapsed_ns < 1_000_000_000);
    }

    #[test]
    fn reconnect_backoff_does_not_collapse_when_tracking_is_pending() {
        let handoff = TrackingHandoff::new();
        assert_eq!(
            handoff.try_publish(snapshot(1, 1)),
            HandoffPublication::Published
        );
        let started = Instant::now();
        handoff.wait_for_stop_or_timeout(Duration::from_millis(30));
        assert!(started.elapsed() >= Duration::from_millis(25));
    }

    #[test]
    fn localhost_worker_handshakes_reconnects_and_sends_latest_tracking() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("localhost TCP binds");
        let control_address = listener.local_addr().unwrap();
        let udp = UdpSocket::bind("127.0.0.1:0").expect("localhost UDP binds");
        udp.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let realtime_address = udp.local_addr().unwrap();
        let (second_session_tx, second_session_rx) = mpsc::sync_channel(1);

        let server = thread::spawn(move || {
            for session_value in [41_u128, 42] {
                let (stream, _) = listener.accept().expect("worker connects");
                let mut control = TcpControlStream::from_stream(stream, CONTROL_FRAME_LIMIT)
                    .expect("accepted stream is valid");
                receive_client_hello(&mut control);
                let session_id = SessionId::new(session_value);
                send_server_hello(&mut control, session_id);
                if session_value == 41 {
                    send_test_control(
                        &mut control,
                        Envelope {
                            version: current_version(),
                            session_id,
                            message: Message::Disconnect(Disconnect {
                                sequence: Sequence::new(2),
                                reason: DisconnectReason::Requested,
                            }),
                        },
                    );
                    drop(control);
                    continue;
                }

                second_session_tx.send(()).unwrap();
                let mut received_tracking = None;
                let mut completed_sync = false;
                let mut buffer = [0_u8; DATAGRAM_LIMIT];
                while received_tracking.is_none() || !completed_sync {
                    let (bytes, peer) =
                        udp.recv_from(&mut buffer).expect("worker datagram arrives");
                    let envelope = decode_message(&buffer[..bytes]).expect("valid worker datagram");
                    if envelope.session_id != session_id {
                        continue;
                    }
                    match envelope.message {
                        Message::ClockSyncRequest(request) => {
                            let response = Envelope {
                                version: current_version(),
                                session_id,
                                message: Message::ClockSyncResponse(ClockSyncResponse {
                                    sequence: request.sequence,
                                    t1: request.t1,
                                    t2: TimestampNs::new(ClockDomain::Pc, 2_000_000),
                                    t3: TimestampNs::new(ClockDomain::Pc, 2_001_000),
                                }),
                            };
                            let mut response_bytes = [0_u8; DATAGRAM_LIMIT];
                            let written = encode_message(&response, &mut response_bytes).unwrap();
                            udp.send_to(&response_bytes[..written], peer).unwrap();
                        }
                        Message::ClockSyncComplete(_) => completed_sync = true,
                        Message::Tracking(tracking) => received_tracking = Some(tracking),
                        Message::Heartbeat(_) => {}
                        _ => panic!("unexpected M6 worker datagram"),
                    }
                }
                return received_tracking.expect("tracking was received");
            }
            panic!("server did not establish the second session")
        });

        let config = NetworkWorkerConfig {
            connect_timeout: Duration::from_millis(100),
            handshake_timeout: Duration::from_secs(1),
            reconnect_backoff: Duration::from_millis(5),
            maximum_tracking_age: Duration::from_secs(1),
            clock_sync_interval: Duration::from_millis(10),
            clock_sync_timeout: Duration::from_millis(250),
            heartbeat_interval: Duration::from_millis(50),
            ..NetworkWorkerConfig::m6_debug(control_address, realtime_address)
        };
        let ticks = Arc::new(AtomicU64::new(1_000_000));
        let clock_ticks = Arc::clone(&ticks);
        let worker = spawn_network_worker(config, move || {
            Ok(TimestampNs::new(
                ClockDomain::Headset,
                clock_ticks.fetch_add(1_000, Ordering::Relaxed),
            ))
        })
        .expect("worker starts");
        let handoff = worker.handoff();
        second_session_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("worker reconnects after the first server closes");
        handoff.try_publish(snapshot(1_000_000, 1));

        let tracking = server.join().expect("server thread completes");
        assert_eq!(tracking.reference_space_generation, Some(1));
        assert!(tracking.controllers[0].is_some());
        let report = worker
            .shutdown(Duration::from_secs(1))
            .expect("connected worker stops within its bound");
        assert!(report.sessions_established >= 2);
        assert!(report.reconnects >= 1);
        assert!(report.tracking_sent >= 1);
        assert!(report.clock_sync_completions_sent >= 1);
        assert_eq!(report.handoff.taken, 1);
    }

    #[test]
    fn controlled_stereo_is_explicit_and_rejects_other_layouts_and_invalid_sizes() {
        let stereo = parse_debug_endpoints(
            "control=127.0.0.1:3000\nrealtime=127.0.0.1:3001\nvideo=pcvr-avc-sbs",
        )
        .unwrap();
        assert!(stereo.avc_fixture_sink && stereo.avc_native_sink && stereo.pcvr_avc_sbs);
        assert!(!stereo.headset_optics);
        let stereo_headset = parse_debug_endpoints(
            "control=127.0.0.1:3000\nrealtime=127.0.0.1:3001\nvideo=pcvr-avc-sbs\noptics=headset",
        )
        .unwrap();
        assert!(stereo_headset.headset_optics);
        assert!(parse_debug_endpoints(
            "control=127.0.0.1:3000\nrealtime=127.0.0.1:3001\nvideo=pcvr-avc-sbs\noptics=invalid",
        )
        .is_err());
        assert_eq!(stereo.avc_dimensions(), (640, 360));
        assert_eq!(stereo.poll_interval, Duration::from_micros(250));
        assert_eq!(stereo.clock_sync_interval, Duration::from_millis(250));
        let good = snail_protocol::StreamProtocolConfiguration {
            stream: snail_core::StreamConfiguration::new(640, 360, 30_000, 8_000_000).unwrap(),
            codec: CodecId::AVC,
            view_layout: ViewLayout::StereoSideBySide,
        };
        assert!(stereo.accepts_video(good, IMMERSIVE));
        // Desktop content (UX-11) is mono and needs the PCVR build.
        let desktop = snail_protocol::StreamContent::Desktop { source_id: 42 };
        let mono_1080p = snail_protocol::StreamProtocolConfiguration {
            stream: snail_core::StreamConfiguration::new(1_920, 1_080, 60_000, 20_000_000).unwrap(),
            view_layout: ViewLayout::Mono,
            ..good
        };
        assert!(stereo.accepts_video(mono_1080p, desktop));
        assert!(!stereo.accepts_video(mono_1080p, IMMERSIVE));
        assert!(!stereo.accepts_video(good, desktop));
        assert!(stereo.accepts_video(
            snail_protocol::StreamProtocolConfiguration {
                stream: snail_core::StreamConfiguration::new(2_560, 720, 90_000, 12_000_000)
                    .unwrap(),
                ..good
            },
            IMMERSIVE
        ));
        for layout in [ViewLayout::Mono, ViewLayout::StereoTopBottom] {
            assert!(!stereo.accepts_video(
                snail_protocol::StreamProtocolConfiguration {
                    view_layout: layout,
                    ..good
                },
                IMMERSIVE
            ));
        }
        for (w, h, hz) in [(641, 360, 30_000), (640, 361, 30_000), (4_098, 720, 90_000)] {
            assert!(!stereo.accepts_video(
                snail_protocol::StreamProtocolConfiguration {
                    stream: snail_core::StreamConfiguration::new(w, h, hz, 8_000_000).unwrap(),
                    ..good
                },
                IMMERSIVE
            ));
        }
        let mono = parse_debug_endpoints(
            "control=127.0.0.1:3000\nrealtime=127.0.0.1:3001\nvideo=avc-native-sink",
        )
        .unwrap();
        assert!(!mono.pcvr_avc_sbs && !mono.accepts_video(good, IMMERSIVE));
        assert!(mono.accepts_video(
            snail_protocol::StreamProtocolConfiguration {
                stream: snail_core::StreamConfiguration::new(1_280, 720, 90_000, 8_000_000)
                    .unwrap(),
                codec: CodecId::AVC,
                view_layout: ViewLayout::Mono,
            },
            IMMERSIVE
        ));
        assert_eq!(mono.poll_interval, Duration::from_millis(1));
        let mut invalid = stereo;
        invalid.avc_native_sink = false;
        assert!(invalid.validate().is_err());
    }

    #[test]
    fn localhost_worker_readies_assembles_and_releases_m7_stream() {
        exercise_bounded_video_worker(false, false);
    }

    #[test]
    fn localhost_worker_negotiates_and_reassembles_real_avc_replay() {
        exercise_bounded_video_worker(true, false);
    }

    #[test]
    fn localhost_worker_negotiates_sbs_and_keeps_exact_rendered_pose() {
        exercise_bounded_video_worker(true, true);
    }

    fn exercise_bounded_video_worker(avc: bool, stereo: bool) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("localhost TCP binds");
        let control_address = listener.local_addr().unwrap();
        let udp = UdpSocket::bind("127.0.0.1:0").expect("localhost UDP binds");
        udp.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let realtime_address = udp.local_addr().unwrap();
        let mut config = NetworkWorkerConfig::m6_debug(control_address, realtime_address);
        config.avc_fixture_sink = avc;
        config.avc_native_sink = stereo;
        config.pcvr_avc_sbs = stereo;
        let (allow_stop_tx, allow_stop_rx) = mpsc::sync_channel(1);

        let server = thread::spawn(move || {
            let (stream, _) = listener.accept().expect("worker connects");
            let mut control = TcpControlStream::from_stream(stream, CONTROL_FRAME_LIMIT)
                .expect("accepted stream is valid");
            receive_client_hello(&mut control);
            let session_id = SessionId::new(77);
            send_test_control(
                &mut control,
                Envelope {
                    version: current_version(),
                    session_id,
                    message: Message::ServerHello(ServerHello {
                        sequence: Sequence::new(0),
                        accepted_version: current_version(),
                        session_id,
                        capabilities: super::capabilities_for(config),
                    }),
                },
            );
            let stream_id = snail_protocol::StreamId::new(9).unwrap();
            let configuration = snail_protocol::StreamProtocolConfiguration {
                stream: if avc {
                    let (w, h) = config.avc_dimensions();
                    snail_core::StreamConfiguration::new(
                        w,
                        h,
                        30_000,
                        if stereo { 8_000_000 } else { 1_000_000 },
                    )
                    .unwrap()
                } else {
                    snail_core::StreamConfiguration::new(64, 64, 90_000, 1_000_000).unwrap()
                },
                codec: if avc {
                    CodecId::AVC
                } else {
                    CodecId::SYNTHETIC_LAB
                },
                view_layout: if stereo {
                    ViewLayout::StereoSideBySide
                } else {
                    ViewLayout::Mono
                },
            };
            send_test_control(
                &mut control,
                Envelope {
                    version: current_version(),
                    session_id,
                    message: Message::StreamStart(StreamStart {
                        sequence: Sequence::new(1),
                        stream_id,
                        config_revision: 1,
                        initial_frame_id: snail_core::FrameId::new(1),
                        configuration,
                        content: snail_protocol::StreamContent::Immersive,
                    }),
                },
            );
            let ready = receive_test_control(&mut control);
            assert!(matches!(
                ready.message,
                Message::StreamReady(StreamReady {
                    stream_id: ready_stream,
                    config_revision: 1,
                    ..
                }) if ready_stream == stream_id
            ));

            let mut buffer = [0_u8; DATAGRAM_LIMIT];
            let (tracking, peer) = loop {
                let (bytes, peer) = udp.recv_from(&mut buffer).expect("worker datagram arrives");
                let envelope = decode_message(&buffer[..bytes]).unwrap();
                if envelope.session_id == session_id {
                    if let Message::Tracking(tracking) = envelope.message {
                        break (tracking, peer);
                    }
                }
            };
            let frame_id = snail_core::FrameId::new(1);
            let bytes = crate::avc_fixture::startup_bytes(stereo);
            let table = snail_codec::parse_annex_b_access_units::<8>(bytes).unwrap();
            let unit = table.bytes(bytes, 0).unwrap();
            let frame_length = if avc {
                unit.len()
            } else {
                crate::video::SYNTHETIC_FRAME_BYTES
            };
            let fragment_bytes = crate::video::LEGACY_FRAGMENT_DATA_BYTES;
            let packet_count = frame_length.div_ceil(fragment_bytes);
            let order: Vec<usize> = if avc {
                (0..packet_count).rev().chain(std::iter::once(0)).collect()
            } else {
                vec![3, 0, 0, 2, 1]
            };
            for packet_index in order {
                let offset = packet_index * fragment_bytes;
                let length = fragment_bytes.min(frame_length - offset);
                let payload: Vec<u8> = if avc {
                    unit[offset..offset + length].to_vec()
                } else {
                    (0..length)
                        .map(|relative| {
                            let index = offset + relative;
                            let frame_term = frame_id.get().wrapping_mul(31);
                            let index_term = u64::try_from(index).unwrap().wrapping_mul(17);
                            frame_term.wrapping_add(index_term).rem_euclid(251) as u8
                        })
                        .collect()
                };
                let packet = snail_protocol::VideoPacket {
                    sequence: Sequence::new(packet_index as u32),
                    stream_id,
                    metadata: snail_protocol::FrameMetadata {
                        frame_id,
                        config_revision: 1,
                        source_time: TimestampNs::new(ClockDomain::Pc, 5_000_000),
                        target_display_time: tracking.target_display_time,
                        render_pose_time: tracking.pose_time,
                        render_pose: tracking.head.pose,
                        reference_space_generation: tracking.reference_space_generation.unwrap(),
                        flags: if avc {
                            snail_protocol::FrameFlags::KEYFRAME
                        } else {
                            snail_protocol::FrameFlags::DISCARDABLE
                        },
                    },
                    packet_index: packet_index as u16,
                    packet_count: packet_count as u16,
                    fragment_offset: offset as u32,
                    encoded_frame_len: frame_length as u32,
                    payload: &payload,
                };
                let mut encoded = [0_u8; DATAGRAM_LIMIT];
                let written = encode_message(
                    &Envelope {
                        version: current_version(),
                        session_id,
                        message: Message::Video(packet),
                    },
                    &mut encoded,
                )
                .unwrap();
                udp.send_to(&encoded[..written], peer).unwrap();
            }

            allow_stop_rx.recv_timeout(Duration::from_secs(3)).unwrap();
            send_test_control(
                &mut control,
                Envelope {
                    version: current_version(),
                    session_id,
                    message: Message::StreamStop(snail_protocol::StreamStop {
                        sequence: Sequence::new(2),
                        stream_id,
                        reason: snail_protocol::StreamStopReason::Requested,
                    }),
                },
            );
            let disconnect = receive_test_control(&mut control);
            assert!(matches!(disconnect.message, Message::Disconnect(_)));
        });

        let ticks = Arc::new(AtomicU64::new(1_000_000_000));
        let clock_ticks = Arc::clone(&ticks);
        let worker = spawn_network_worker(
            NetworkWorkerConfig {
                connect_timeout: Duration::from_millis(100),
                reconnect_backoff: Duration::from_millis(50),
                peer_timeout: Duration::from_secs(1),
                ..config
            },
            move || {
                Ok(TimestampNs::new(
                    ClockDomain::Headset,
                    clock_ticks.fetch_add(1_000, Ordering::Relaxed),
                ))
            },
        )
        .expect("worker starts");
        let mut sample = snapshot(1_000_010_000, 1);
        if stereo {
            sample.head.pose.position = [0.1, -0.2, 0.3];
            sample.head.pose.orientation = [0.0, 0.1_f32.sin(), 0.0, 0.1_f32.cos()];
        }
        sample.target_display_time = TimestampNs::new(ClockDomain::Headset, 10_000_000_000);
        worker.handoff().try_publish(sample);
        let video_handoff = worker.video_handoff();
        let started = Instant::now();
        let completed = loop {
            if let Some(frame) = video_handoff.try_take() {
                break frame;
            }
            assert!(started.elapsed() < Duration::from_secs(2));
            thread::sleep(Duration::from_millis(1));
        };
        assert_eq!(completed.metadata.frame_id.get(), 1);
        if avc {
            assert_eq!(
                &*completed.bytes,
                snail_codec::parse_annex_b_access_units::<8>(crate::avc_fixture::startup_bytes(
                    stereo
                ))
                .unwrap()
                .bytes(crate::avc_fixture::startup_bytes(stereo), 0)
                .unwrap()
            );
        }
        assert_eq!(
            completed.metadata.target_display_time,
            sample.target_display_time
        );
        assert_eq!(completed.metadata.render_pose, sample.head.pose);
        assert_eq!(completed.metadata.render_pose_time, sample.pose_time);
        allow_stop_tx.send(()).unwrap();
        thread::sleep(Duration::from_millis(20));
        let report = worker.shutdown(Duration::from_secs(1)).unwrap();
        server.join().unwrap();
        assert_eq!(report.stream_starts, 1);
        assert_eq!(report.stream_ready_sent, 1);
        assert_eq!(report.stream_stops, 1);
        if !avc {
            assert_eq!(report.video_datagrams_received, 5);
        }
        assert_eq!(report.video_assembly.frames_completed, 1);
        if !avc {
            assert_eq!(report.video_assembly.duplicate_fragments, 1);
        }
        assert_eq!(report.video_assembly.retained_storage_bytes, 0);
        assert_eq!(report.video_handoff.published, 1);
        assert_eq!(report.video_handoff.taken, 1);
        assert!(!report.video_handoff.retained);
    }

    fn receive_client_hello(control: &mut TcpControlStream) {
        let started = Instant::now();
        loop {
            match control.try_receive().expect("control receive succeeds") {
                ControlReceiveOutcome::Frame(frame) => {
                    let envelope = decode_message(frame).expect("valid ClientHello");
                    assert!(matches!(envelope.message, Message::ClientHello(_)));
                    assert_eq!(envelope.session_id.get(), 0);
                    return;
                }
                ControlReceiveOutcome::WouldBlock => {
                    assert!(started.elapsed() < Duration::from_secs(1));
                    thread::yield_now();
                }
            }
        }
    }

    fn receive_test_control(control: &mut TcpControlStream) -> Envelope<'static> {
        let started = Instant::now();
        loop {
            match control.try_receive().expect("control receive succeeds") {
                ControlReceiveOutcome::Frame(frame) => {
                    let envelope = decode_message(frame).expect("valid control message");
                    return match envelope.message {
                        Message::StreamReady(value) => Envelope {
                            version: envelope.version,
                            session_id: envelope.session_id,
                            message: Message::StreamReady(value),
                        },
                        Message::Disconnect(value) => Envelope {
                            version: envelope.version,
                            session_id: envelope.session_id,
                            message: Message::Disconnect(value),
                        },
                        Message::KeyframeRequest(value) => Envelope {
                            version: envelope.version,
                            session_id: envelope.session_id,
                            message: Message::KeyframeRequest(value),
                        },
                        // These fake PCs echo SETTINGS_V1 but have no settings.
                        Message::SettingsQuery(_) => continue,
                        _ => panic!("unexpected test control message"),
                    };
                }
                ControlReceiveOutcome::WouldBlock => {
                    assert!(started.elapsed() < Duration::from_secs(1));
                    thread::yield_now();
                }
            }
        }
    }

    fn send_server_hello(control: &mut TcpControlStream, session_id: SessionId) {
        send_test_control(
            control,
            Envelope {
                version: current_version(),
                session_id,
                message: Message::ServerHello(ServerHello {
                    sequence: Sequence::new(1),
                    accepted_version: current_version(),
                    session_id,
                    capabilities: quest_capabilities(),
                }),
            },
        );
    }

    fn send_test_control(control: &mut TcpControlStream, envelope: Envelope<'_>) {
        let mut bytes = [0_u8; CONTROL_FRAME_LIMIT];
        let written = encode_message(&envelope, &mut bytes).unwrap();
        let started = Instant::now();
        let mut outcome = control.try_send(&bytes[..written]).unwrap();
        while outcome == ControlSendOutcome::Pending {
            assert!(started.elapsed() < Duration::from_secs(1));
            thread::yield_now();
            outcome = control.poll_flush().unwrap();
        }
    }

    #[test]
    fn m10_clock_mapper_and_latency_hooks_record_pose_age_and_mapped_e2e() {
        use snail_timing::{ClockOffsetNs, ClockSyncEstimate};

        let handoff = VideoHandoff::new();
        handoff.begin_generation();
        let session = SessionId::new(42);
        let estimate = ClockSyncEstimate {
            offset_pc_to_headset: ClockOffsetNs::new(10_000_000),
            best_rtt: DurationNs::new(1_000_000),
            uncertainty: DurationNs::new(500_000),
            updated_at: TimestampNs::new(ClockDomain::Headset, 25_000_000),
            revision: 4,
            samples_used: 4,
        };
        let mapper =
            ClockMapper::new(session, estimate, QUEST_MAPPING_MAX_AGE).expect("valid mapper");
        handoff.publish_clock_mapper(session, mapper);

        handoff.observe_present_timing(
            TimestampNs::new(ClockDomain::Headset, 30_000_000),
            TimestampNs::new(ClockDomain::Headset, 10_000_000),
            TimestampNs::new(ClockDomain::Pc, 1_000),
        );

        let report = handoff.report();
        let pose = report
            .e2e_latency
            .pose_age_at_present
            .expect("pose age sampled");
        assert_eq!(pose.p50_ns, 20_000_000);
        let mapped = report
            .e2e_latency
            .source_mapped_to_present
            .expect("mapped e2e sampled via ClockMapper");
        // mapped(source) = 1_000 + 10_000_000; present - mapped = 19_999_000
        assert_eq!(mapped.p50_ns, 19_999_000);
        assert_eq!(report.clock_mapper_revisions, 4);

        handoff.clear_clock_mapper();
        assert_eq!(handoff.report().clock_mapper_revisions, 0);
    }

    #[test]
    fn negotiated_geometry_updates_atomically_and_clears_on_end() {
        let handoff = VideoHandoff::new();
        assert_eq!(handoff.negotiated_geometry(), None);
        handoff.set_negotiated_geometry(1_280, 720);
        handoff.begin_generation();
        assert_eq!(handoff.negotiated_geometry(), Some((1_280, 720)));
        handoff.set_negotiated_geometry(2_560, 720);
        assert_eq!(handoff.negotiated_geometry(), Some((2_560, 720)));
        handoff.end_generation();
        assert_eq!(handoff.negotiated_geometry(), None);
        assert_eq!(handoff.negotiated_codec(), snail_codec::VideoCodec::Avc);

        handoff.set_negotiated_stream(3_664, 1_920, CodecId::HEVC);
        handoff.begin_generation();
        assert_eq!(handoff.negotiated_geometry(), Some((3_664, 1_920)));
        assert_eq!(handoff.negotiated_codec(), snail_codec::VideoCodec::Hevc);
        handoff.end_generation();
        assert_eq!(handoff.negotiated_geometry(), None);
        assert_eq!(handoff.negotiated_codec(), snail_codec::VideoCodec::Avc);

        let pcvr = parse_debug_endpoints(
            "control=127.0.0.1:3000\nrealtime=127.0.0.1:3001\nvideo=pcvr-avc-sbs",
        )
        .unwrap();
        let caps = super::capabilities_for(pcvr);
        assert!(caps.codecs.contains(CodecId::HEVC));
        assert!(caps.codecs.contains(CodecId::AVC));
        let stream =
            snail_core::StreamConfiguration::new(3_664, 1_920, 72_000, 65_000_000).unwrap();
        assert!(pcvr.accepts_video(
            snail_protocol::StreamProtocolConfiguration {
                stream,
                codec: CodecId::HEVC,
                view_layout: ViewLayout::StereoSideBySide,
            },
            IMMERSIVE
        ));
    }

    #[test]
    fn dynamic_stream_start_updates_geometry_and_generation_within_same_session() {
        let config = NetworkWorkerConfig {
            avc_fixture_sink: true,
            avc_native_sink: true,
            pcvr_avc_sbs: true,
            ..NetworkWorkerConfig::m6_debug(
                SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 39451),
                SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 39452),
            )
        };
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let client_stream = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (server_stream, _) = listener.accept().unwrap();
        let client_ctl = TcpControlStream::from_stream(client_stream, CONTROL_FRAME_LIMIT).unwrap();
        let server_ctl = TcpControlStream::from_stream(server_stream, CONTROL_FRAME_LIMIT).unwrap();
        let session_id = SessionId::new(99);
        let mut session = NetworkSession {
            version: current_version(),
            control: client_ctl,
            udp: UdpTransport::bind(
                SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
                DATAGRAM_LIMIT,
            )
            .unwrap(),
            session_id,
            negotiated_features: CapabilityFlags::HEAD_POSE,
            negotiated_codecs: CodecSet::EMPTY.with(CodecId::AVC),
        };
        let handoff = TrackingHandoff::new();
        let video_handoff = VideoHandoff::new();
        let desktop = DesktopHandle::default();
        let mut report = NetworkWorkerReport::default();
        let mut active_stream = None;

        let make_start = |seq, sid, rev, w, h, first_fid| StreamStart {
            sequence: Sequence::new(seq),
            stream_id: snail_protocol::StreamId::new(sid).unwrap(),
            config_revision: rev,
            initial_frame_id: FrameId::new(first_fid),
            configuration: snail_protocol::StreamProtocolConfiguration {
                stream: snail_core::StreamConfiguration::new(w, h, 90_000, 8_000_000).unwrap(),
                codec: CodecId::AVC,
                view_layout: ViewLayout::StereoSideBySide,
            },
            content: snail_protocol::StreamContent::Immersive,
        };

        handle_session_control(
            SessionControl::StreamStart(make_start(1, 1, 1, 1_280, 360, 1)),
            config,
            &handoff,
            &video_handoff,
            &desktop,
            &mut session,
            &mut report,
            &mut active_stream,
        )
        .unwrap();
        let gen1 = video_handoff.shared.generation.load(Ordering::Acquire);
        assert_eq!(video_handoff.negotiated_geometry(), Some((1_280, 360)));

        // Reconfigure on same SessionId (new stream_id + higher config_revision).
        handle_session_control(
            SessionControl::StreamStart(make_start(2, 2, 2, 2_560, 720, 5)),
            config,
            &handoff,
            &video_handoff,
            &desktop,
            &mut session,
            &mut report,
            &mut active_stream,
        )
        .unwrap();
        let gen2 = video_handoff.shared.generation.load(Ordering::Acquire);
        assert!(gen2 > gen1);
        assert_eq!(video_handoff.negotiated_geometry(), Some((2_560, 720)));
        assert_eq!(report.stream_starts, 2);
        assert_eq!(report.stream_ready_sent, 2);

        // Stale same-stream lower revision is rejected.
        handle_session_control(
            SessionControl::StreamStart(make_start(3, 2, 1, 1_280, 360, 6)),
            config,
            &handoff,
            &video_handoff,
            &desktop,
            &mut session,
            &mut report,
            &mut active_stream,
        )
        .unwrap();
        assert_eq!(report.invalid_control_frames, 1);
        assert_eq!(video_handoff.negotiated_geometry(), Some((2_560, 720)));
        assert_eq!(video_handoff.desktop_source(), None);

        // The PC switches to its desktop (UX-11): a mono stream of monitor 42.
        handle_session_control(
            SessionControl::StreamStart(StreamStart {
                configuration: snail_protocol::StreamProtocolConfiguration {
                    stream: snail_core::StreamConfiguration::new(1_920, 1_080, 60_000, 8_000_000)
                        .unwrap(),
                    codec: CodecId::AVC,
                    view_layout: ViewLayout::Mono,
                },
                content: snail_protocol::StreamContent::Desktop { source_id: 42 },
                ..make_start(4, 4, 3, 1_920, 1_080, 9)
            }),
            config,
            &handoff,
            &video_handoff,
            &desktop,
            &mut session,
            &mut report,
            &mut active_stream,
        )
        .unwrap();
        assert_eq!(video_handoff.desktop_source(), Some(42));
        assert_eq!(desktop.view().showing, Some(42));
        assert_eq!(video_handoff.negotiated_geometry(), Some((1_920, 1_080)));

        let mut server_ctl = server_ctl;
        let r1 = receive_test_control(&mut server_ctl);
        let r2 = receive_test_control(&mut server_ctl);
        assert!(matches!(
            r1.message,
            Message::StreamReady(StreamReady {
                config_revision: 1,
                ..
            })
        ));
        assert!(matches!(
            r2.message,
            Message::StreamReady(StreamReady {
                config_revision: 2,
                ..
            })
        ));
    }

    /// Settings messages the worker sent, owned; other control frames are
    /// skipped.
    #[derive(Debug, PartialEq)]
    enum SentSettings {
        Query(Sequence),
        Update {
            sequence: Sequence,
            base_revision: u32,
            changes: Vec<snail_protocol::SettingEntry>,
        },
    }

    fn receive_sent_settings(
        control: &mut TcpControlStream,
        within: Duration,
    ) -> Option<(ProtocolVersion, SentSettings)> {
        let started = Instant::now();
        while started.elapsed() < within {
            match control.try_receive().expect("control receive succeeds") {
                ControlReceiveOutcome::Frame(frame) => {
                    let envelope = decode_message(frame).expect("valid control message");
                    let sent = match envelope.message {
                        Message::SettingsQuery(query) => SentSettings::Query(query.sequence),
                        Message::SettingsUpdate(update) => SentSettings::Update {
                            sequence: update.sequence,
                            base_revision: update.base_revision,
                            changes: update.changes.iter().collect(),
                        },
                        _ => continue,
                    };
                    return Some((envelope.version, sent));
                }
                ControlReceiveOutcome::WouldBlock => thread::sleep(Duration::from_millis(1)),
            }
        }
        None
    }

    /// Starts a PCVR worker against a fake PC that answers in `version` with
    /// every feature the headset asked for. Returns the worker, the PC end of
    /// the control stream and the session.
    fn settings_session(
        version: ProtocolVersion,
    ) -> (NetworkWorkerHandle, TcpControlStream, SessionId) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let udp = UdpSocket::bind("127.0.0.1:0").unwrap();
        let mut config = NetworkWorkerConfig::m6_debug(
            listener.local_addr().unwrap(),
            udp.local_addr().unwrap(),
        );
        config.pcvr_avc_sbs = true;
        config.avc_native_sink = true;
        config.avc_fixture_sink = true;
        config.connect_timeout = Duration::from_millis(200);
        config.peer_timeout = Duration::from_secs(2);
        let ticks = Arc::new(AtomicU64::new(1_000_000_000));
        let worker = spawn_network_worker(config, move || {
            Ok(TimestampNs::new(
                ClockDomain::Headset,
                ticks.fetch_add(1_000, Ordering::Relaxed),
            ))
        })
        .expect("worker spawns");
        let (stream, _) = listener.accept().unwrap();
        let mut control = TcpControlStream::from_stream(stream, CONTROL_FRAME_LIMIT).unwrap();
        let started = Instant::now();
        let features = loop {
            match control.try_receive().unwrap() {
                ControlReceiveOutcome::Frame(frame) => {
                    let Message::ClientHello(hello) = decode_message(frame).unwrap().message else {
                        panic!("expected ClientHello");
                    };
                    break hello.capabilities.features;
                }
                ControlReceiveOutcome::WouldBlock => {
                    assert!(started.elapsed() < Duration::from_secs(1));
                    thread::yield_now();
                }
            }
        };
        assert!(features.contains(CapabilityFlags::SETTINGS_V1));
        let session_id = SessionId::new(77);
        send_test_control(
            &mut control,
            Envelope {
                version,
                session_id,
                message: Message::ServerHello(ServerHello {
                    sequence: Sequence::new(1),
                    accepted_version: version,
                    session_id,
                    capabilities: EndpointCapabilities {
                        limits: Capabilities::new(2560, 1440, 90_000, 100_000_000).unwrap(),
                        codecs: CodecSet::EMPTY.with(CodecId::AVC),
                        features,
                    },
                }),
            },
        );
        (worker, control, session_id)
    }

    fn wait_for_settings(
        handle: &RemoteSettingsHandle,
        done: impl Fn(&crate::remote_settings::RemoteSettings) -> bool,
    ) -> crate::remote_settings::RemoteSettings {
        let started = Instant::now();
        loop {
            let state = handle.snapshot();
            if done(&state) {
                return state;
            }
            assert!(started.elapsed() < Duration::from_secs(2), "{state:?}");
            thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn worker_reads_and_changes_pc_settings_over_control() {
        use crate::remote_settings::{UpdateRefused, UpdateResult};
        use snail_protocol::{
            SettingApply, SettingDescriptor, SettingEntry, SettingId, SettingOutcome, SettingRange,
            SettingResult, SettingValue, SettingsResult, SettingsSnapshot,
        };

        let version = current_version();
        let (worker, mut control, sid) = settings_session(version);
        let settings = worker.remote_settings();

        // The worker asks right after the handshake, before any stream.
        let (sent_version, query) =
            receive_sent_settings(&mut control, Duration::from_secs(2)).expect("query sent");
        assert_eq!(sent_version, version);
        assert!(matches!(query, SentSettings::Query(_)));
        let descriptors = [SettingDescriptor {
            id: SettingId::BITRATE_KBPS,
            value: SettingValue::U32(8_000),
            range: SettingRange::U32 {
                minimum: 1_000,
                maximum: 100_000,
                step: 1_000,
            },
            apply: SettingApply::Live,
        }];
        send_test_control(
            &mut control,
            Envelope {
                version,
                session_id: sid,
                message: Message::SettingsSnapshot(SettingsSnapshot {
                    sequence: Sequence::new(2),
                    revision: 1,
                    settings: WireList::new(&descriptors),
                }),
            },
        );
        let state = wait_for_settings(&settings, |state| state.snapshot.is_some());
        assert!(state.available);
        assert_eq!(state.snapshot.unwrap().settings, descriptors);

        let change = SettingEntry {
            id: SettingId::BITRATE_KBPS,
            value: SettingValue::U32(20_000),
        };
        let request = settings.request_update(&[change]).unwrap();
        assert_eq!(settings.request_update(&[change]), Err(UpdateRefused::Busy));
        let Some((
            _,
            SentSettings::Update {
                sequence,
                base_revision,
                changes,
            },
        )) = receive_sent_settings(&mut control, Duration::from_secs(2))
        else {
            panic!("expected the update");
        };
        assert_eq!((base_revision, changes), (1, vec![change]));
        let results = [SettingResult {
            id: SettingId::BITRATE_KBPS,
            outcome: SettingOutcome::Applied,
        }];
        send_test_control(
            &mut control,
            Envelope {
                version,
                session_id: sid,
                message: Message::SettingsResult(SettingsResult {
                    sequence: Sequence::new(3),
                    update_sequence: sequence,
                    revision: 2,
                    results: WireList::new(&results),
                }),
            },
        );
        let state = wait_for_settings(&settings, |state| state.last_result.is_some());
        assert_eq!(state.pending, None);
        assert_eq!(
            state.last_result,
            Some(UpdateResult {
                request,
                revision: 2,
                results: results.to_vec(),
            })
        );

        let report = worker.shutdown(Duration::from_secs(2)).unwrap();
        assert_eq!(report.invalid_control_frames, 0);
        assert!(
            !settings.snapshot().available,
            "cleared when the session ends"
        );
    }

    #[test]
    fn worker_lists_pc_monitors_and_sends_the_users_pick() {
        use snail_protocol::{Source, SourceKind, SourceList};

        let version = current_version();
        let (worker, mut control, sid) = settings_session(version);
        let desktop = worker.desktop();
        let monitor = |id, name| Source {
            id,
            kind: SourceKind::Monitor,
            width: 1_920,
            height: 1_080,
            refresh_millihz: 144_000,
            name,
        };
        let sources = [monitor(80, "DP-1"), monitor(81, "HDMI-A-1")];
        send_test_control(
            &mut control,
            Envelope {
                version,
                session_id: sid,
                message: Message::SourceList(SourceList {
                    sequence: Sequence::new(2),
                    sources: WireList::new(&sources),
                }),
            },
        );
        let started = Instant::now();
        while desktop.view().monitors.len() != 2 {
            assert!(started.elapsed() < Duration::from_secs(2), "no monitors");
            thread::sleep(Duration::from_millis(1));
        }
        let view = desktop.view();
        assert!(view.available);
        assert_eq!(view.monitors[1].name, "HDMI-A-1");

        assert!(desktop.select(81));
        let started = Instant::now();
        let picked = loop {
            assert!(
                started.elapsed() < Duration::from_secs(2),
                "no SourceSelect"
            );
            match control.try_receive().unwrap() {
                ControlReceiveOutcome::Frame(frame) => match decode_message(frame).unwrap().message
                {
                    Message::SourceSelect(select) => break select.source_id,
                    // The settings query sent after the handshake.
                    Message::SettingsQuery(_) => {}
                    other => panic!("unexpected {other:?}"),
                },
                ControlReceiveOutcome::WouldBlock => thread::sleep(Duration::from_millis(1)),
            }
        };
        assert_eq!(picked, 81);

        let report = worker.shutdown(Duration::from_secs(2)).unwrap();
        assert_eq!(report.invalid_control_frames, 0);
        assert!(!desktop.view().available, "cleared when the session ends");
    }

    #[test]
    fn worker_never_sends_settings_to_a_v06_pc() {
        use crate::remote_settings::UpdateRefused;
        use snail_protocol::{SettingEntry, SettingId, SettingValue};

        let (worker, mut control, _) = settings_session(ProtocolVersion::new(0, 6));
        let settings = worker.remote_settings();
        // `begin_session` has run once the handle changed.
        let started = Instant::now();
        while settings.revision() == 0 {
            assert!(started.elapsed() < Duration::from_secs(2));
            thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(
            receive_sent_settings(&mut control, Duration::from_millis(150)),
            None
        );
        assert!(!settings.snapshot().available);
        settings.request_refresh();
        assert_eq!(
            settings.request_update(&[SettingEntry {
                id: SettingId::ABR,
                value: SettingValue::Bool(false),
            }]),
            Err(UpdateRefused::Unavailable)
        );
        assert_eq!(
            receive_sent_settings(&mut control, Duration::from_millis(50)),
            None
        );
        worker.shutdown(Duration::from_secs(2)).unwrap();
    }

    #[test]
    fn worker_dispatches_compact_video_shards_and_recovers_with_fec() {
        compact_video_session_recovers_with_fec(current_version());
    }

    /// A v0.6 PC that negotiates (RFC-0006) answers this build's newer hello in
    /// v0.6; its `StreamStart` has no content suffix and is still immersive.
    #[test]
    fn worker_streams_from_a_v06_server_that_negotiates() {
        compact_video_session_recovers_with_fec(ProtocolVersion::new(0, 6));
    }

    fn compact_video_session_recovers_with_fec(version: ProtocolVersion) {
        let server_ctl_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let server_udp = UdpSocket::bind("127.0.0.1:0").unwrap();
        server_udp
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let control_addr = server_ctl_listener.local_addr().unwrap();
        let udp_addr = server_udp.local_addr().unwrap();
        let mut config = NetworkWorkerConfig::m6_debug(control_addr, udp_addr);
        config.pcvr_avc_sbs = true;
        config.avc_native_sink = true;
        config.avc_fixture_sink = true;
        config.connect_timeout = Duration::from_millis(200);
        config.reconnect_backoff = Duration::from_millis(50);
        config.peer_timeout = Duration::from_secs(2);

        let ticks = Arc::new(AtomicU64::new(1_000_000_000));
        let clock_ticks = Arc::clone(&ticks);
        let worker = spawn_network_worker(config, move || {
            Ok(TimestampNs::new(
                ClockDomain::Headset,
                clock_ticks.fetch_add(1_000, Ordering::Relaxed),
            ))
        })
        .expect("worker spawns");

        let (stream, _) = server_ctl_listener.accept().unwrap();
        let mut server_ctl = TcpControlStream::from_stream(stream, CONTROL_FRAME_LIMIT).unwrap();
        let started = Instant::now();
        let client_hello_features = loop {
            match server_ctl.try_receive().unwrap() {
                ControlReceiveOutcome::Frame(frame) => {
                    let env = decode_message(frame).unwrap();
                    let Message::ClientHello(ch) = env.message else {
                        panic!("expected ClientHello");
                    };
                    break ch.capabilities.features;
                }
                ControlReceiveOutcome::WouldBlock => {
                    assert!(started.elapsed() < Duration::from_secs(1));
                    thread::yield_now();
                }
            }
        };
        assert!(client_hello_features.contains(CapabilityFlags::COMPACT_VIDEO_FEC));

        let sid = SessionId::new(91);
        let caps = EndpointCapabilities {
            limits: Capabilities::new(2560, 1440, 90_000, 100_000_000).unwrap(),
            codecs: CodecSet::EMPTY.with(CodecId::AVC),
            features: client_hello_features,
        };
        send_test_control(
            &mut server_ctl,
            Envelope {
                version,
                session_id: sid,
                message: Message::ServerHello(ServerHello {
                    sequence: Sequence::new(1),
                    accepted_version: version,
                    session_id: sid,
                    capabilities: caps,
                }),
            },
        );
        let stream_id = snail_protocol::StreamId::new(1).unwrap();
        send_test_control(
            &mut server_ctl,
            Envelope {
                version,
                session_id: sid,
                message: Message::StreamStart(StreamStart {
                    sequence: Sequence::new(2),
                    stream_id,
                    config_revision: 1,
                    initial_frame_id: FrameId::new(1),
                    configuration: snail_protocol::StreamProtocolConfiguration {
                        stream: snail_core::StreamConfiguration::new(1280, 720, 90_000, 50_000_000)
                            .unwrap(),
                        codec: CodecId::AVC,
                        view_layout: ViewLayout::StereoSideBySide,
                    },
                    content: snail_protocol::StreamContent::Immersive,
                }),
            },
        );
        let ready = receive_test_control(&mut server_ctl);
        assert!(matches!(ready.message, Message::StreamReady(_)));
        assert_eq!(
            ready.version, version,
            "the session keeps the server's minor"
        );

        let mut snap = snapshot(1_000_010_000, 1);
        snap.target_display_time = TimestampNs::new(ClockDomain::Headset, 10_000_000_000);
        let _ = worker.handoff().try_publish(snap);
        let mut buf = [0_u8; DATAGRAM_LIMIT];
        let client_udp = loop {
            let (len, peer) = server_udp.recv_from(&mut buf).unwrap();
            if let Ok(env) = decode_message(&buf[..len]) {
                if env.session_id == sid && matches!(env.message, Message::Tracking(_)) {
                    break peer;
                }
            }
        };

        // Construct a 15 KB encoded frame, encode via compact VideoShard + XOR FEC,
        // intentionally drop shard 0 (containing FrameMetadata), and verify Quest
        // completes the exact frame in VideoHandoff via XOR parity recovery.
        let frame_bytes: Vec<u8> = (0..15_000).map(|i| (i % 251) as u8).collect();
        let meta = snail_protocol::FrameMetadata {
            frame_id: FrameId::new(1),
            config_revision: 1,
            source_time: TimestampNs::new(ClockDomain::Pc, 555_000),
            target_display_time: TimestampNs::new(ClockDomain::Headset, 9_000_000_000),
            render_pose_time: TimestampNs::new(ClockDomain::Headset, 900_000_000),
            render_pose: snail_core::Pose::IDENTITY,
            reference_space_generation: 1,
            flags: FrameFlags::KEYFRAME,
        };
        let mut meta_bytes = [0_u8; snail_protocol::FRAME_METADATA_LEN];
        snail_protocol::encode_frame_metadata(meta, &mut meta_bytes).unwrap();
        let mut logical =
            Vec::with_capacity(snail_protocol::FRAME_METADATA_LEN + frame_bytes.len());
        logical.extend_from_slice(&meta_bytes);
        logical.extend_from_slice(&frame_bytes);
        let shard_bytes = snail_protocol::MAX_VIDEO_SHARD_BYTES;
        let data_shards = logical.len().div_ceil(shard_bytes) as u16;
        let parity_shards = 1_u16;
        let group_size = snail_protocol::fec::max_group_size(data_shards, parity_shards);

        let mut parity = vec![0_u8; shard_bytes];
        for idx in 0..data_shards {
            let off = usize::from(idx) * shard_bytes;
            let end = (off + shard_bytes).min(logical.len());
            snail_protocol::fec::xor_into(&mut parity, &logical[off..end]);
        }

        let mut datagram = [0_u8; DATAGRAM_LIMIT];
        for idx in 1..data_shards {
            let off = usize::from(idx) * shard_bytes;
            let end = (off + shard_bytes).min(logical.len());
            let len = encode_message(
                &Envelope {
                    version,
                    session_id: sid,
                    message: Message::VideoShard(snail_protocol::VideoShardPacket {
                        sequence: Sequence::new(u32::from(idx)),
                        stream_id,
                        frame_id: meta.frame_id,
                        config_revision: meta.config_revision,
                        target_display_time: meta.target_display_time,
                        flags: meta.flags,
                        payload_total_len: logical.len() as u32,
                        shard_bytes: shard_bytes as u16,
                        data_shards,
                        parity_shards,
                        group_size,
                        shard_index: idx,
                        payload: &logical[off..end],
                    }),
                },
                &mut datagram,
            )
            .unwrap();
            server_udp.send_to(&datagram[..len], client_udp).unwrap();
        }
        let parity_len = encode_message(
            &Envelope {
                version,
                session_id: sid,
                message: Message::VideoShard(snail_protocol::VideoShardPacket {
                    sequence: Sequence::new(u32::from(data_shards)),
                    stream_id,
                    frame_id: meta.frame_id,
                    config_revision: meta.config_revision,
                    target_display_time: meta.target_display_time,
                    flags: meta.flags,
                    payload_total_len: logical.len() as u32,
                    shard_bytes: shard_bytes as u16,
                    data_shards,
                    parity_shards,
                    group_size,
                    shard_index: data_shards,
                    payload: &parity,
                }),
            },
            &mut datagram,
        )
        .unwrap();
        server_udp
            .send_to(&datagram[..parity_len], client_udp)
            .unwrap();

        let video_handoff = worker.video_handoff();
        let deadline = Instant::now() + Duration::from_secs(2);
        let recovered = loop {
            if let Some(f) = video_handoff.try_take() {
                break f;
            }
            assert!(
                Instant::now() < deadline,
                "FEC frame must arrive in VideoHandoff"
            );
            thread::sleep(Duration::from_millis(2));
        };
        assert_eq!(recovered.metadata, meta);
        assert_eq!(&*recovered.bytes, &frame_bytes[..]);

        let report = worker.shutdown(Duration::from_secs(1)).unwrap();
        assert_eq!(report.video_assembly.fec_recovered_shards, 1);
        assert_eq!(report.video_assembly.fec_recovered_frames, 1);
    }

    #[test]
    fn worker_retries_v05_against_exact_version_server_and_ignores_its_parity() {
        // Emulates a pre-RFC-0006 server: it closes any hello that is not exactly
        // v0.5, and its v0.5 parity may use the legacy contiguous grouping.
        let v05 = ProtocolVersion::new(0, 5);
        let server_ctl_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let server_udp = UdpSocket::bind("127.0.0.1:0").unwrap();
        server_udp
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let control_addr = server_ctl_listener.local_addr().unwrap();
        let udp_addr = server_udp.local_addr().unwrap();
        let mut config = NetworkWorkerConfig::m6_debug(control_addr, udp_addr);
        config.pcvr_avc_sbs = true;
        config.avc_native_sink = true;
        config.avc_fixture_sink = true;
        config.connect_timeout = Duration::from_millis(200);
        config.reconnect_backoff = Duration::from_millis(20);
        config.peer_timeout = Duration::from_secs(2);

        let ticks = Arc::new(AtomicU64::new(1_000_000_000));
        let clock_ticks = Arc::clone(&ticks);
        let worker = spawn_network_worker(config, move || {
            Ok(TimestampNs::new(
                ClockDomain::Headset,
                clock_ticks.fetch_add(1_000, Ordering::Relaxed),
            ))
        })
        .expect("worker spawns");

        let receive_hello = |server_ctl: &mut TcpControlStream| {
            let started = Instant::now();
            loop {
                match server_ctl.try_receive().unwrap() {
                    ControlReceiveOutcome::Frame(frame) => {
                        let env = decode_message(frame).unwrap();
                        let Message::ClientHello(ch) = env.message else {
                            panic!("expected ClientHello");
                        };
                        assert_eq!(env.version, ch.version);
                        break (ch.version, ch.capabilities.features);
                    }
                    ControlReceiveOutcome::WouldBlock => {
                        assert!(started.elapsed() < Duration::from_secs(1));
                        thread::yield_now();
                    }
                }
            }
        };

        // The first attempt proposes the newest version and each retry one
        // minor less; the old server hangs up on everything above v0.5.
        let mut expected = current_version();
        while expected != v05 {
            let (stream, _) = server_ctl_listener.accept().unwrap();
            let mut rejected = TcpControlStream::from_stream(stream, CONTROL_FRAME_LIMIT).unwrap();
            let (proposed, _) = receive_hello(&mut rejected);
            assert_eq!(proposed, expected);
            drop(rejected);
            expected = snail_protocol::next_older_proposal(expected).unwrap();
        }

        // The last retry proposes v0.5 and the old server accepts it.
        let (stream, _) = server_ctl_listener.accept().unwrap();
        let mut server_ctl = TcpControlStream::from_stream(stream, CONTROL_FRAME_LIMIT).unwrap();
        let (proposed, client_features) = receive_hello(&mut server_ctl);
        assert_eq!(proposed, v05);

        let sid = SessionId::new(92);
        send_test_control(
            &mut server_ctl,
            Envelope {
                version: v05,
                session_id: sid,
                message: Message::ServerHello(ServerHello {
                    sequence: Sequence::new(1),
                    accepted_version: v05,
                    session_id: sid,
                    capabilities: EndpointCapabilities {
                        limits: Capabilities::new(2560, 1440, 90_000, 100_000_000).unwrap(),
                        codecs: CodecSet::EMPTY.with(CodecId::AVC),
                        features: client_features,
                    },
                }),
            },
        );
        let stream_id = snail_protocol::StreamId::new(1).unwrap();
        send_test_control(
            &mut server_ctl,
            Envelope {
                version: v05,
                session_id: sid,
                message: Message::StreamStart(StreamStart {
                    sequence: Sequence::new(2),
                    stream_id,
                    config_revision: 1,
                    initial_frame_id: FrameId::new(1),
                    configuration: snail_protocol::StreamProtocolConfiguration {
                        stream: snail_core::StreamConfiguration::new(1280, 720, 90_000, 50_000_000)
                            .unwrap(),
                        codec: CodecId::AVC,
                        view_layout: ViewLayout::StereoSideBySide,
                    },
                    content: snail_protocol::StreamContent::Immersive,
                }),
            },
        );
        let ready = receive_test_control(&mut server_ctl);
        assert_eq!(
            ready.version, v05,
            "the whole session uses the negotiated version"
        );
        assert!(matches!(ready.message, Message::StreamReady(_)));

        let mut snap = snapshot(1_000_010_000, 1);
        snap.target_display_time = TimestampNs::new(ClockDomain::Headset, 10_000_000_000);
        let _ = worker.handoff().try_publish(snap);
        let mut buf = [0_u8; DATAGRAM_LIMIT];
        let client_udp = loop {
            let (len, peer) = server_udp.recv_from(&mut buf).unwrap();
            if let Ok(env) = decode_message(&buf[..len]) {
                if env.session_id == sid && matches!(env.message, Message::Tracking(_)) {
                    assert_eq!(env.version, v05);
                    break peer;
                }
            }
        };

        let frame_bytes: Vec<u8> = (0..15_000).map(|i| (i % 247) as u8).collect();
        let meta = snail_protocol::FrameMetadata {
            frame_id: FrameId::new(1),
            config_revision: 1,
            source_time: TimestampNs::new(ClockDomain::Pc, 555_000),
            target_display_time: TimestampNs::new(ClockDomain::Headset, 9_000_000_000),
            render_pose_time: TimestampNs::new(ClockDomain::Headset, 900_000_000),
            render_pose: snail_core::Pose::IDENTITY,
            reference_space_generation: 1,
            flags: FrameFlags::KEYFRAME,
        };
        let mut meta_bytes = [0_u8; snail_protocol::FRAME_METADATA_LEN];
        snail_protocol::encode_frame_metadata(meta, &mut meta_bytes).unwrap();
        let mut logical = meta_bytes.to_vec();
        logical.extend_from_slice(&frame_bytes);
        let shard_bytes = snail_protocol::MAX_VIDEO_SHARD_BYTES;
        let data_shards = logical.len().div_ceil(shard_bytes) as u16;
        // Legacy contiguous v0.5 shape: groups of 5 consecutive shards. It is not a
        // valid interleaved shape, so this also exercises lenient v0.5 validation.
        let group_size = 5_u8;
        let parity_shards = data_shards.div_ceil(u16::from(group_size));
        assert_ne!(
            group_size,
            snail_protocol::fec::max_group_size(data_shards, parity_shards)
        );
        let junk_parity = vec![0xA5_u8; shard_bytes];

        let mut datagram = [0_u8; DATAGRAM_LIMIT];
        // Parity first, so it reaches the assembler while the frame is incomplete.
        let order = (data_shards..data_shards + parity_shards).chain(0..data_shards);
        for idx in order {
            let payload = if idx < data_shards {
                let off = usize::from(idx) * shard_bytes;
                &logical[off..(off + shard_bytes).min(logical.len())]
            } else {
                &junk_parity[..]
            };
            let len = encode_message(
                &Envelope {
                    version: v05,
                    session_id: sid,
                    message: Message::VideoShard(snail_protocol::VideoShardPacket {
                        sequence: Sequence::new(u32::from(idx)),
                        stream_id,
                        frame_id: meta.frame_id,
                        config_revision: meta.config_revision,
                        target_display_time: meta.target_display_time,
                        flags: meta.flags,
                        payload_total_len: logical.len() as u32,
                        shard_bytes: shard_bytes as u16,
                        data_shards,
                        parity_shards,
                        group_size,
                        shard_index: idx,
                        payload,
                    }),
                },
                &mut datagram,
            )
            .unwrap();
            server_udp.send_to(&datagram[..len], client_udp).unwrap();
        }

        let video_handoff = worker.video_handoff();
        let deadline = Instant::now() + Duration::from_secs(2);
        let frame = loop {
            if let Some(f) = video_handoff.try_take() {
                break f;
            }
            assert!(
                Instant::now() < deadline,
                "v0.5 frame must arrive in VideoHandoff"
            );
            thread::sleep(Duration::from_millis(2));
        };
        assert_eq!(frame.metadata, meta);
        assert_eq!(&*frame.bytes, &frame_bytes[..]);

        let connection = worker.connection_status();
        let status = connection.snapshot();
        assert_eq!(status.phase, crate::connection::ConnectionPhase::Streaming);
        assert_eq!(status.negotiated, Some(v05));
        assert!(status.compatibility_mode, "older PC is reported");
        assert_eq!(status.issue, None, "a session clears the downgrade issue");
        assert!(status.attempt > u64::from(current_version().minor - v05.minor));

        let report = worker.shutdown(Duration::from_secs(1)).unwrap();
        assert_eq!(
            connection.snapshot().phase,
            crate::connection::ConnectionPhase::Stopped
        );
        assert_eq!(
            report.version_downgrades,
            u64::from(current_version().minor - v05.minor)
        );
        assert_eq!(report.negotiated_minor, Some(5));
        assert_eq!(
            report.video_assembly.fec_parity_ignored,
            u64::from(parity_shards)
        );
        assert_eq!(report.video_assembly.fec_recovered_shards, 0);
    }
    #[test]
    fn worker_idles_without_a_target_and_follows_changes() {
        use crate::connection::ConnectionPhase;
        let refused = |_: ()| {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let control = listener.local_addr().unwrap();
            drop(listener);
            ServerEndpoints {
                control,
                realtime: "127.0.0.1:9".parse().unwrap(),
            }
        };
        let mut config = product_profile(None, false).unwrap();
        config.reconnect_backoff = Duration::from_millis(10);
        let target = ServerTargetHandle::new(None);
        let worker = spawn_network_worker_with_target(config, target.clone(), || {
            Ok(TimestampNs::new(ClockDomain::Headset, 1_000_000_000))
        })
        .expect("worker spawns without endpoints");
        let connection = worker.connection_status();
        let wait = |want: &dyn Fn(&crate::connection::ConnectionStatus) -> bool| {
            let deadline = Instant::now() + Duration::from_secs(2);
            loop {
                let status = connection.snapshot();
                if want(&status) {
                    return status;
                }
                assert!(Instant::now() < deadline, "{status:?}");
                thread::sleep(Duration::from_millis(2));
            }
        };
        let idle = wait(&|status| status.phase == ConnectionPhase::Idle);
        assert_eq!((idle.server, idle.attempt), (None, 0));

        let first = refused(());
        assert!(worker.server_target().set(Some(first)));
        let failing = wait(&|status| status.phase == ConnectionPhase::Retrying);
        assert_eq!(failing.server, Some(first.control));
        assert!(failing.issue.is_some());

        let second = refused(());
        target.set(Some(second));
        let moved = wait(&|status| status.server == Some(second.control));
        assert!(moved.issue.is_none() || moved.phase == ConnectionPhase::Retrying);

        target.set(None);
        let idle = wait(&|status| status.phase == ConnectionPhase::Idle);
        assert_eq!((idle.server, idle.issue), (None, None));
        worker.shutdown(Duration::from_secs(1)).unwrap();
        assert!(product_profile(Some("bogus"), false).is_err());
    }

    #[test]
    fn refused_connection_is_reported_as_server_not_running() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let control_addr = listener.local_addr().unwrap();
        drop(listener);
        let mut config =
            NetworkWorkerConfig::m6_debug(control_addr, "127.0.0.1:9".parse().unwrap());
        config.reconnect_backoff = Duration::from_millis(10);
        let worker = spawn_network_worker(config, || {
            Ok(TimestampNs::new(ClockDomain::Headset, 1_000_000_000))
        })
        .expect("worker spawns");
        let connection = worker.connection_status();
        let deadline = Instant::now() + Duration::from_secs(2);
        let status = loop {
            let status = connection.snapshot();
            if status.attempt >= 2 && status.phase == crate::connection::ConnectionPhase::Retrying {
                break status;
            }
            assert!(
                Instant::now() < deadline,
                "worker keeps retrying: {status:?}"
            );
            thread::sleep(Duration::from_millis(2));
        };
        assert_eq!(
            status.issue,
            Some(crate::connection::ConnectionIssue::ServerNotRunning)
        );
        assert_eq!(status.server, Some(control_addr));
        assert!(status.summary().contains("is snail-server running?"));
        worker.shutdown(Duration::from_secs(1)).unwrap();
    }

    #[test]
    fn video_handoff_protects_unread_keyframe_and_tracks_flush_and_recovery() {
        let handoff = VideoHandoff::new();
        handoff.begin_generation();
        let make = |id, flags| CompleteSyntheticFrame {
            metadata: snail_protocol::FrameMetadata {
                frame_id: snail_core::FrameId::new(id),
                config_revision: 1,
                source_time: TimestampNs::new(ClockDomain::Pc, id),
                target_display_time: TimestampNs::new(ClockDomain::Headset, 100 + id),
                render_pose_time: TimestampNs::new(ClockDomain::Headset, 90 + id),
                render_pose: Pose::IDENTITY,
                reference_space_generation: 1,
                flags,
            },
            bytes: vec![id as u8; 16].into_boxed_slice(),
        };

        assert_eq!(
            handoff.try_publish(make(1, FrameFlags::KEYFRAME)),
            VideoPublishOutcome::Published
        );
        assert!(handoff.has_pending_keyframe());
        // Dependent frame must never overwrite an unread keyframe.
        assert_eq!(
            handoff.try_publish(make(2, FrameFlags::REFERENCE_FRAME)),
            VideoPublishOutcome::DependentDroppedBehindKeyframe
        );
        assert_eq!(handoff.report().dependent_dropped_behind_keyframe, 1);
        assert!(handoff.has_pending_keyframe());

        // Flush keeps a pending keyframe intact while bumping the flush epoch.
        let epoch_before = handoff.decoder_flush_epoch();
        handoff.request_decoder_flush();
        assert_eq!(handoff.decoder_flush_epoch(), epoch_before + 1);
        assert!(handoff.has_pending_keyframe());

        // A newer keyframe may supersede an older unread keyframe.
        assert_eq!(
            handoff.try_publish(make(3, FrameFlags::KEYFRAME)),
            VideoPublishOutcome::Replaced
        );
        assert_eq!(handoff.try_take().unwrap().metadata.frame_id.get(), 3);
        assert!(!handoff.has_pending_keyframe());

        // Flush clears an unread dependent frame.
        assert_eq!(
            handoff.try_publish(make(4, FrameFlags::REFERENCE_FRAME)),
            VideoPublishOutcome::Published
        );
        handoff.request_decoder_flush();
        assert!(handoff.try_take().is_none());

        // Sink recovery counter round-trips cleanly.
        handoff.request_decoder_recovery();
        handoff.request_decoder_recovery();
        assert_eq!(handoff.report().decoder_recovery_requests, 2);
        assert_eq!(handoff.take_decoder_recovery_requests(), 2);
        assert_eq!(handoff.take_decoder_recovery_requests(), 0);
    }

    #[test]
    fn decoder_recovery_signal_triggers_keyframe_request_over_control() {
        let version = current_version();
        let (worker, mut control, sid) = settings_session(version);
        // Consume initial SettingsQuery sent on connect.
        let _ = receive_sent_settings(&mut control, Duration::from_secs(2));

        let stream_id = snail_protocol::StreamId::new(1).unwrap();
        send_test_control(
            &mut control,
            Envelope {
                version,
                session_id: sid,
                message: Message::StreamStart(StreamStart {
                    sequence: Sequence::new(2),
                    stream_id,
                    config_revision: 1,
                    initial_frame_id: FrameId::new(1),
                    configuration: snail_protocol::StreamProtocolConfiguration {
                        stream: snail_core::StreamConfiguration::new(1280, 720, 90_000, 50_000_000)
                            .unwrap(),
                        codec: CodecId::AVC,
                        view_layout: ViewLayout::StereoSideBySide,
                    },
                    content: snail_protocol::StreamContent::Immersive,
                }),
            },
        );
        let ready = receive_test_control(&mut control);
        assert!(matches!(ready.message, Message::StreamReady(_)));

        // Simulate decode_sink breaking chain / tripping watchdog.
        worker.video_handoff().request_decoder_recovery();
        let req = receive_test_control(&mut control);
        assert!(matches!(
            req.message,
            Message::KeyframeRequest(KeyframeRequest {
                stream_id: req_stream,
                reason: KeyframeReason::FrameLoss,
                ..
            }) if req_stream == stream_id
        ));
        let report = worker.shutdown(Duration::from_secs(1)).unwrap();
        assert!(report.keyframe_requests_sent >= 1);
        assert_eq!(report.video_handoff.decoder_recovery_requests, 1);
    }

    #[test]
    fn capabilities_for_refresh_advertises_observed_headset_rate() {
        let config = product_profile(Some("pcvr-avc-sbs"), true).unwrap();
        assert_eq!(
            capabilities_for_refresh(config, 0)
                .limits
                .max_refresh_rate_millihz(),
            120_000
        );
        assert_eq!(
            capabilities_for_refresh(config, 72_000)
                .limits
                .max_refresh_rate_millihz(),
            72_000
        );
        assert_eq!(
            capabilities_for_refresh(config, 90_000)
                .limits
                .max_refresh_rate_millihz(),
            90_000
        );
        let handoff = VideoHandoff::new();
        assert_eq!(handoff.headset_refresh_millihz(), 0);
        handoff.set_headset_refresh_millihz(72_000);
        assert_eq!(handoff.headset_refresh_millihz(), 72_000);
        // Out-of-range values are ignored.
        handoff.set_headset_refresh_millihz(10_000);
        assert_eq!(handoff.headset_refresh_millihz(), 72_000);
        let caps = capabilities_for_refresh(config, 90_000);
        assert!(caps.features.contains(CapabilityFlags::AUDIO_V1));
        assert!(caps.features.contains(CapabilityFlags::MIC_V1));
    }

    #[test]
    fn worker_accepts_downlink_audio_packets_in_v09_session() {
        let server_ctl_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let server_udp = UdpSocket::bind("127.0.0.1:0").unwrap();
        server_udp
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let control_addr = server_ctl_listener.local_addr().unwrap();
        let udp_addr = server_udp.local_addr().unwrap();
        let mut config = NetworkWorkerConfig::m6_debug(control_addr, udp_addr);
        config.pcvr_avc_sbs = true;
        config.avc_native_sink = true;
        config.avc_fixture_sink = true;
        config.connect_timeout = Duration::from_millis(200);
        config.reconnect_backoff = Duration::from_millis(50);
        config.peer_timeout = Duration::from_secs(2);

        let ticks = Arc::new(AtomicU64::new(1_000_000_000));
        let clock_ticks = Arc::clone(&ticks);
        let worker = spawn_network_worker(config, move || {
            Ok(TimestampNs::new(
                ClockDomain::Headset,
                clock_ticks.fetch_add(1_000, Ordering::Relaxed),
            ))
        })
        .unwrap();
        let (stream, _) = server_ctl_listener.accept().unwrap();
        let mut control =
            TcpControlStream::from_stream(stream, MAX_RELIABLE_MESSAGE_BYTES).unwrap();
        let version = current_version();
        let sid = SessionId::new(99);
        let started = Instant::now();
        let features = loop {
            match control.try_receive().unwrap() {
                ControlReceiveOutcome::Frame(frame) => {
                    let env = decode_message(frame).unwrap();
                    let Message::ClientHello(hello) = env.message else {
                        panic!("expected ClientHello");
                    };
                    break hello.capabilities.features;
                }
                ControlReceiveOutcome::WouldBlock => {
                    assert!(started.elapsed() < Duration::from_secs(2));
                    thread::sleep(Duration::from_millis(1));
                }
            }
        };
        send_test_control(
            &mut control,
            Envelope {
                version,
                session_id: sid,
                message: Message::ServerHello(ServerHello {
                    sequence: Sequence::new(1),
                    accepted_version: version,
                    session_id: sid,
                    capabilities: EndpointCapabilities {
                        limits: Capabilities::new(2560, 1440, 90_000, 100_000_000).unwrap(),
                        codecs: CodecSet::EMPTY.with(CodecId::AVC),
                        features,
                    },
                }),
            },
        );
        let _ = receive_sent_settings(&mut control, Duration::from_secs(2));

        let stream_id = snail_protocol::StreamId::new(1).unwrap();
        send_test_control(
            &mut control,
            Envelope {
                version,
                session_id: sid,
                message: Message::StreamStart(StreamStart {
                    sequence: Sequence::new(2),
                    stream_id,
                    config_revision: 1,
                    initial_frame_id: FrameId::new(1),
                    configuration: snail_protocol::StreamProtocolConfiguration {
                        stream: snail_core::StreamConfiguration::new(1280, 720, 90_000, 50_000_000)
                            .unwrap(),
                        codec: CodecId::AVC,
                        view_layout: ViewLayout::StereoSideBySide,
                    },
                    content: snail_protocol::StreamContent::Immersive,
                }),
            },
        );
        let ready = receive_test_control(&mut control);
        assert!(matches!(ready.message, Message::StreamReady(_)));

        // Wait for the client's first UDP datagram (clock sync) to discover its UDP port.
        let mut rx_buf = [0_u8; DATAGRAM_LIMIT];
        let (_, client_udp_addr) = server_udp.recv_from(&mut rx_buf).unwrap();

        // Send 3 downlink PCM16 AudioPackets over UDP and verify the worker receives them.
        let pcm = [0_u8; snail_audio::DOWNLINK_FRAME_BYTES];
        let mut tx_buf = [0_u8; DATAGRAM_LIMIT];
        for seq in 1..=3_u32 {
            let len = encode_message(
                &Envelope {
                    version,
                    session_id: sid,
                    message: Message::AudioPacket(AudioPacket {
                        sequence: Sequence::new(seq),
                        stream_id,
                        direction: AudioDirection::Downlink,
                        codec: AudioCodecId::PcmS16Le,
                        channels: snail_audio::DOWNLINK_CHANNELS,
                        sample_rate_hz: DEFAULT_AUDIO_SAMPLE_RATE_HZ,
                        frame_samples: DEFAULT_AUDIO_FRAME_SAMPLES,
                        payload: &pcm,
                    }),
                },
                &mut tx_buf,
            )
            .unwrap();
            server_udp.send_to(&tx_buf[..len], client_udp_addr).unwrap();
        }
        thread::sleep(Duration::from_millis(60));
        let report = worker.shutdown(Duration::from_secs(2)).unwrap();
        assert_eq!(report.negotiated_minor, Some(version.minor));
        assert!(
            report.downlink_audio_packets_received >= 3,
            "expected >= 3 downlink audio packets, got {}",
            report.downlink_audio_packets_received
        );
        assert_eq!(report.invalid_datagrams, 0);
    }

    #[test]
    fn desktop_layer_capability_is_gated_by_surface_swapchain_support() {
        let mut config = NetworkWorkerConfig::m6_debug(
            "127.0.0.1:39451".parse().unwrap(),
            "127.0.0.1:39452".parse().unwrap(),
        );
        config.avc_fixture_sink = true;
        config.avc_native_sink = true;
        config.pcvr_avc_sbs = true;

        config.desktop_layer_supported = true;
        assert!(capabilities_for_refresh(config, 72_000)
            .features
            .contains(CapabilityFlags::DESKTOP_LAYER_V1));

        config.desktop_layer_supported = false;
        let features = capabilities_for_refresh(config, 72_000).features;
        assert!(!features.contains(CapabilityFlags::DESKTOP_LAYER_V1));
        assert!(features.contains(CapabilityFlags::DESKTOP_OVERLAY_V1));
    }
}
