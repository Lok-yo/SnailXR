//! Headless simulated SnailXR client protocol engine (`discover` + handshake + sync + tracking + video + FEC + SSW + settings + desktop).

use std::collections::VecDeque;
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use snail_core::{Capabilities, ClockDomain, DurationNs, FrameId, SessionId, TimestampNs};
use snail_protocol::{
    accepts_negotiated_version, capability_negotiated, current_version, decode_message,
    encode_message, next_older_proposal, AudioCodecId, AudioDirection, AudioPacket,
    CapabilityFlags, ClientHello, ClockSyncComplete, ClockSyncRequest, CodecId, CodecSet,
    DesktopOverlay, Disconnect, DisconnectReason, EndpointCapabilities, Envelope, FrameFlags,
    Heartbeat, KeyEvent, KeyframeReason, KeyframeRequest, Message, ProtocolVersion, Sequence,
    SettingEntry,
    SettingOutcome, SettingsQuery, SettingsUpdate, SourceKind, SourceSelect, StreamContent,
    StreamId, StreamReady, VideoFeedback, ViewLayout, WireList, DEFAULT_AUDIO_FRAME_SAMPLES,
    DEFAULT_AUDIO_SAMPLE_RATE_HZ, DISCOVERY_PORT, LAN_DATAGRAM_BYTES, MAX_RELIABLE_MESSAGE_BYTES,
    SETTINGS_DESKTOP_MINOR, SSW_MINOR,
};
use snail_ssw::SswMode;
use snail_timing::{
    ClockMapper, ClockSyncConfig, ClockSyncEstimator, ClockSyncSample, MonotonicClock,
};
use snail_transport::{
    Channel, ControlReceiveOutcome, ControlSendOutcome, RealtimePacket, ReceiveOutcome,
    SocketTuning, TcpControlStream, UdpTransport,
};

use crate::assembler::{AssemblyReport, CompletedFrame, VideoAssembler, VideoPacketTracker};
use crate::discovery::{discover_servers, DiscoveredServer, DiscoveryQuery};
use crate::impairment::{LinkImpairment, LinkImpairmentConfig, LinkStats};
use crate::motion::{InputPattern, MotionPattern, TrackingGenerator};
use crate::recorder::{
    verify_with_ffprobe, BitstreamValidator, FfprobeSummary, FrameCsvRow, FrameCsvWriter,
    LivePreview, StreamRecorder, ValidationReport,
};
use crate::repl::{spawn_stdin_reader, ReplCommand, REPL_HELP_TEXT};
use crate::settings_cli::{
    format_settings_result, format_settings_snapshot, parse_setting_assignment,
};
use crate::ssw::{SswSimState, SswSummary};

/// Preset capability/timing profile for different server entry points.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SimProfile {
    Auto,
    Pcvr,
    Synthetic,
    TrackingOnly,
}

impl SimProfile {
    pub fn parse(s: &str) -> Result<Self, String> {
        match s.trim().to_ascii_lowercase().as_str() {
            "auto" => Ok(Self::Auto),
            "pcvr" | "serve" => Ok(Self::Pcvr),
            "synthetic" | "avc-fixture" | "lab" => Ok(Self::Synthetic),
            "tracking" | "tracking-only" | "m6" => Ok(Self::TrackingOnly),
            other => Err(format!(
                "unknown profile '{other}' (expected auto|pcvr|synthetic|tracking)"
            )),
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Pcvr => "pcvr",
            Self::Synthetic => "synthetic",
            Self::TrackingOnly => "tracking",
        }
    }
}

/// Bounded quantile summary of microsecond latency/delay samples.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct DelaySummary {
    pub samples: u64,
    pub min_us: Option<u64>,
    pub p50_us: Option<u64>,
    pub p95_us: Option<u64>,
    pub max_us: Option<u64>,
}

struct DelayWindow {
    cap: usize,
    total: u64,
    vals: VecDeque<u64>,
}

impl DelayWindow {
    fn new(cap: usize) -> Self {
        Self {
            cap: cap.max(16),
            total: 0,
            vals: VecDeque::with_capacity(cap.max(16)),
        }
    }

    fn observe(&mut self, us: u64) {
        self.total = self.total.saturating_add(1);
        if self.vals.len() >= self.cap {
            self.vals.pop_front();
        }
        self.vals.push_back(us);
    }

    fn summary(&self) -> DelaySummary {
        if self.vals.is_empty() {
            return DelaySummary::default();
        }
        let mut sorted: Vec<u64> = self.vals.iter().copied().collect();
        sorted.sort_unstable();
        let len = sorted.len();
        let p50_idx = (len * 50).div_ceil(100).saturating_sub(1).min(len - 1);
        let p95_idx = (len * 95).div_ceil(100).saturating_sub(1).min(len - 1);
        DelaySummary {
            samples: self.total,
            min_us: Some(sorted[0]),
            p50_us: Some(sorted[p50_idx]),
            p95_us: Some(sorted[p95_idx]),
            max_us: Some(sorted[len - 1]),
        }
    }
}

/// Pass/fail expectations checked at the end of a simulation run.
#[derive(Clone, Debug, Default)]
pub struct SimExpectations {
    pub min_frames: Option<u64>,
    pub min_keyframes: Option<u64>,
    pub min_tracking_samples: Option<u64>,
    pub min_fec_recovered_shards: Option<u64>,
    pub expect_ssw_fields: Option<u64>,
    pub expect_haptics: Option<u64>,
    pub expect_desktop_sources: Option<usize>,
    pub expect_settings: bool,
    pub max_annexb_errors: Option<u64>,
    pub expect_protocol_minor: Option<u16>,
    pub expect_clean_bye: bool,
    pub min_audio_packets: Option<u64>,
    pub min_mic_packets_sent: Option<u64>,
}

/// Complete configuration for a simulated headset session.
#[derive(Clone, Debug)]
pub struct SimConfig {
    pub profile: SimProfile,
    pub control_addr: SocketAddr,
    pub realtime_addr: Option<SocketAddr>,
    pub discover: bool,
    pub discovery_port: u16,
    pub server_name_filter: Option<String>,
    pub server_id_filter: Option<[u8; 16]>,
    pub discovery_timeout: Duration,
    pub bind_ip: IpAddr,
    pub local_udp_port: u16,
    pub device_name: String,
    pub duration: Duration,
    pub max_frames: Option<u64>,
    pub tracking_hz: u32,
    pub horizon_ms: Option<u64>,
    pub motion: MotionPattern,
    pub input: InputPattern,
    pub controllers: u8,
    pub recenter_at_ms: Option<u64>,
    pub max_protocol: Option<ProtocolVersion>,
    pub codec_override: Option<CodecId>,
    pub max_width: Option<u32>,
    pub max_height: Option<u32>,
    pub max_refresh_millihz: Option<u32>,
    pub max_bitrate_bps: Option<u64>,
    pub disable_fec: bool,
    pub disable_desktop: bool,
    pub disable_ssw: bool,
    pub disable_audio: bool,
    pub disable_mic: bool,
    pub mic_tone_hz: Option<f32>,
    pub desktop_overlay_test: bool,
    pub ssw_mode: SswMode,
    pub impairment: LinkImpairmentConfig,
    pub decode_ms: u64,
    pub record_path: Option<PathBuf>,
    pub record_before_keyframe: bool,
    pub verify_ffprobe: bool,
    pub csv_path: Option<PathBuf>,
    pub preview: bool,
    pub preview_cmd: Option<String>,
    pub query_settings: bool,
    pub set_settings: Vec<String>,
    pub select_source: Option<String>,
    pub send_bye: bool,
    pub interactive: bool,
    pub quiet: bool,
    pub expectations: SimExpectations,
}

impl Default for SimConfig {
    fn default() -> Self {
        Self {
            profile: SimProfile::Auto,
            control_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 39_451),
            realtime_addr: None,
            discover: false,
            discovery_port: DISCOVERY_PORT,
            server_name_filter: None,
            server_id_filter: None,
            discovery_timeout: Duration::from_secs(3),
            bind_ip: IpAddr::V4(Ipv4Addr::UNSPECIFIED),
            local_udp_port: 0,
            device_name: "SnailXR-HeadsetSim".to_string(),
            duration: Duration::from_secs(5),
            max_frames: None,
            tracking_hz: 90,
            horizon_ms: None,
            motion: MotionPattern::Figure8,
            input: InputPattern::Idle,
            controllers: 2,
            recenter_at_ms: None,
            max_protocol: None,
            codec_override: None,
            max_width: None,
            max_height: None,
            max_refresh_millihz: None,
            max_bitrate_bps: None,
            disable_fec: false,
            disable_desktop: false,
            disable_ssw: false,
            disable_audio: false,
            disable_mic: false,
            mic_tone_hz: None,
            desktop_overlay_test: false,
            ssw_mode: SswMode::Auto,
            impairment: LinkImpairmentConfig::default(),
            decode_ms: 0,
            record_path: None,
            record_before_keyframe: false,
            verify_ffprobe: false,
            csv_path: None,
            preview: false,
            preview_cmd: None,
            query_settings: false,
            set_settings: Vec::new(),
            select_source: None,
            send_bye: true,
            interactive: false,
            quiet: false,
            expectations: SimExpectations::default(),
        }
    }
}

/// Cached desktop source item returned by v0.7 `SourceList`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CachedDesktopSource {
    pub id: u32,
    pub name: String,
    pub kind: SourceKind,
    pub width: u32,
    pub height: u32,
    pub refresh_millihz: u32,
}

/// Stream start configuration received from server.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ObservedStreamConfig {
    pub width: u32,
    pub height: u32,
    pub refresh_millihz: u32,
    pub codec: CodecId,
    pub view_layout: ViewLayout,
    pub bitrate_bps: u64,
    pub content: String,
}

/// Complete report emitted by [`run_simulation`].
#[derive(Clone, Debug)]
pub struct SimReport {
    pub discovered: Option<DiscoveredServer>,
    pub negotiated_version: ProtocolVersion,
    pub negotiated_features: CapabilityFlags,
    pub session_id: SessionId,
    pub elapsed_ms: u64,
    pub stream_starts: u64,
    pub stream_stops: u64,
    pub last_stream: Option<ObservedStreamConfig>,
    pub clock_synced: bool,
    pub clock_samples: usize,
    pub tracking_sent: u64,
    pub recenter_count: u32,
    pub heartbeats_sent: u64,
    pub haptics_received: u64,
    pub feedback_sent: u64,
    pub keyframe_requests_sent: u64,
    pub settings_snapshots_received: u64,
    pub latest_settings_revision: Option<u32>,
    pub settings_updates_sent: u64,
    pub settings_updates_accepted: u64,
    pub settings_updates_rejected: u64,
    pub desktop_sources: Vec<CachedDesktopSource>,
    pub source_selects_sent: u64,
    pub audio_packets_received: u64,
    pub mic_packets_sent: u64,
    pub desktop_overlay_updates_sent: u64,
    pub assembly: AssemblyReport,
    pub validation: ValidationReport,
    pub link: LinkStats,
    pub ssw: SswSummary,
    pub queueing_delay_us: DelaySummary,
    pub assembly_delay_us: DelaySummary,
    pub encode_to_rx_us: DelaySummary,
    pub recording_path: Option<PathBuf>,
    pub recording_frames: u64,
    pub recording_bytes: u64,
    pub ffprobe: Option<FfprobeSummary>,
    pub server_bye_received: bool,
    pub client_bye_sent: bool,
}

impl SimReport {
    /// Format a compact, human-readable multi-line report.
    pub fn format_human(&self) -> String {
        let mut out = String::new();
        use std::fmt::Write as _;
        let _ = writeln!(
            out,
            "SnailXR headset-sim | session={:032x} proto=v{}.{} features=0x{:x} elapsed={}ms",
            self.session_id.get(),
            self.negotiated_version.major,
            self.negotiated_version.minor,
            self.negotiated_features.bits(),
            self.elapsed_ms
        );
        if let Some(ref stream) = self.last_stream {
            let _ = writeln!(
                out,
                "  stream: {}x{} @ {:.1}Hz codec={:?} layout={:?} bitrate={}kbps content={} starts={}",
                stream.width,
                stream.height,
                stream.refresh_millihz as f64 / 1000.0,
                stream.codec,
                stream.view_layout,
                stream.bitrate_bps / 1000,
                stream.content,
                self.stream_starts
            );
        }
        let _ = writeln!(
            out,
            "  clock: synced={} samples={} | tracking_sent={} recenters={} haptics_rx={}",
            self.clock_synced,
            self.clock_samples,
            self.tracking_sent,
            self.recenter_count,
            self.haptics_received
        );
        let _ = writeln!(
            out,
            "  video: completed={} keyframes={} dropped_incomplete={} pkts_rx={} bytes_rx={}",
            self.assembly.frames_completed,
            self.assembly.keyframes_completed,
            self.assembly.frames_dropped_incomplete,
            self.assembly.packets_received,
            self.assembly.bytes_received
        );
        let _ = writeln!(
            out,
            "  fec: data={} parity={} shards_recovered={} groups_recovered={} unrecoverable={}",
            self.assembly.fec_data_shards,
            self.assembly.fec_parity_shards,
            self.assembly.fec_shards_recovered,
            self.assembly.fec_groups_recovered,
            self.assembly.fec_unrecoverable_frames
        );
        let _ = writeln!(
            out,
            "  annexb: valid={} invalid={} idr={} synthetic={}",
            self.validation.valid_annexb_frames,
            self.validation.invalid_annexb_frames,
            self.validation.idr_frames,
            self.validation.synthetic_frames
        );
        let _ = writeln!(
            out,
            "  delay_us: queue(p50={:?} p95={:?} max={:?}) assembly(p50={:?} p95={:?}) e2e(p50={:?} p95={:?})",
            self.queueing_delay_us.p50_us,
            self.queueing_delay_us.p95_us,
            self.queueing_delay_us.max_us,
            self.assembly_delay_us.p50_us,
            self.assembly_delay_us.p95_us,
            self.encode_to_rx_us.p50_us,
            self.encode_to_rx_us.p95_us
        );
        let _ = writeln!(
            out,
            "  ssw: fields_decoded={} chunks={} real={} synth={} skip_no_field={}",
            self.ssw.fields_decoded,
            self.ssw.chunks_received,
            self.ssw.real_frames,
            self.ssw.synth_frames,
            self.ssw.skip_no_field
        );
        if self.audio_packets_received > 0
            || self.mic_packets_sent > 0
            || self.desktop_overlay_updates_sent > 0
        {
            let _ = writeln!(
                out,
                "  v0.9: audio_rx={} mic_tx={} desktop_overlay_tx={}",
                self.audio_packets_received, self.mic_packets_sent, self.desktop_overlay_updates_sent
            );
        }
        if self.recording_path.is_some() {
            let _ = writeln!(
                out,
                "  record: frames={} bytes={} ffprobe={:?}",
                self.recording_frames, self.recording_bytes, self.ffprobe
            );
        }
        out
    }

    /// Minimal dependency-free JSON serialization for scripts/benchmarks.
    pub fn to_json_string(&self) -> String {
        let mut s = String::from("{");
        use std::fmt::Write as _;
        let _ = write!(
            s,
            "\"session_id\":\"{:032x}\",\"protocol_major\":{},\"protocol_minor\":{},\"features_bits\":{},\"elapsed_ms\":{},\"clock_synced\":{},\"clock_samples\":{},\"tracking_sent\":{},\"recenter_count\":{},\"stream_starts\":{},\"stream_stops\":{},\"haptics_received\":{},\"audio_packets_received\":{},\"mic_packets_sent\":{},\"desktop_overlay_updates_sent\":{},\"frames_completed\":{},\"keyframes_completed\":{},\"frames_dropped_incomplete\":{},\"packets_received\":{},\"bytes_received\":{},\"fec_data_shards\":{},\"fec_parity_shards\":{},\"fec_shards_recovered\":{},\"fec_groups_recovered\":{},\"fec_unrecoverable_frames\":{},\"valid_annexb_frames\":{},\"invalid_annexb_frames\":{},\"idr_frames\":{},\"synthetic_frames\":{},\"ssw_fields_decoded\":{},\"ssw_chunks_received\":{},\"ssw_synth_frames\":{},\"ssw_real_frames\":{},\"settings_snapshots_received\":{},\"settings_updates_accepted\":{},\"desktop_sources_count\":{},\"queue_delay_p50_us\":{},\"queue_delay_p95_us\":{},\"assembly_p50_us\":{},\"e2e_p50_us\":{},\"recording_frames\":{},\"recording_bytes\":{},\"server_bye_received\":{},\"client_bye_sent\":{}",
            self.session_id.get(),
            self.negotiated_version.major,
            self.negotiated_version.minor,
            self.negotiated_features.bits(),
            self.elapsed_ms,
            self.clock_synced,
            self.clock_samples,
            self.tracking_sent,
            self.recenter_count,
            self.stream_starts,
            self.stream_stops,
            self.haptics_received,
            self.audio_packets_received,
            self.mic_packets_sent,
            self.desktop_overlay_updates_sent,
            self.assembly.frames_completed,
            self.assembly.keyframes_completed,
            self.assembly.frames_dropped_incomplete,
            self.assembly.packets_received,
            self.assembly.bytes_received,
            self.assembly.fec_data_shards,
            self.assembly.fec_parity_shards,
            self.assembly.fec_shards_recovered,
            self.assembly.fec_groups_recovered,
            self.assembly.fec_unrecoverable_frames,
            self.validation.valid_annexb_frames,
            self.validation.invalid_annexb_frames,
            self.validation.idr_frames,
            self.validation.synthetic_frames,
            self.ssw.fields_decoded,
            self.ssw.chunks_received,
            self.ssw.synth_frames,
            self.ssw.real_frames,
            self.settings_snapshots_received,
            self.settings_updates_accepted,
            self.desktop_sources.len(),
            self.queueing_delay_us.p50_us.unwrap_or(0),
            self.queueing_delay_us.p95_us.unwrap_or(0),
            self.assembly_delay_us.p50_us.unwrap_or(0),
            self.encode_to_rx_us.p50_us.unwrap_or(0),
            self.recording_frames,
            self.recording_bytes,
            self.server_bye_received,
            self.client_bye_sent
        );
        if let Some(ref fp) = self.ffprobe {
            let _ = write!(
                s,
                ",\"ffprobe_codec\":\"{}\",\"ffprobe_width\":{},\"ffprobe_height\":{},\"ffprobe_frames\":{}",
                crate::escape_json_str(&fp.codec_name),
                fp.width,
                fp.height,
                fp.nb_read_frames
            );
        }
        s.push('}');
        s
    }
}

/// Run an end-to-end simulated headset session against a live SnailXR server.
pub fn run_simulation(cfg: &SimConfig) -> Result<SimReport, String> {
    // Validate CLI --set assignments upfront so syntax errors fail before connecting.
    for expr in &cfg.set_settings {
        parse_setting_assignment(expr)?;
    }

    let clock = MonotonicClock::new(ClockDomain::Headset);

    // 1. Optional LAN/localhost discovery.
    let mut discovered = None;
    let (control_addr, realtime_target) = if cfg.discover {
        let query = DiscoveryQuery {
            port: cfg.discovery_port,
            bind_ip: cfg.bind_ip,
            timeout: cfg.discovery_timeout,
            probe_interval: Duration::from_millis(200),
            broadcast: true,
            unicast_targets: Vec::new(),
            max_results: Some(1),
            name_filter: cfg.server_name_filter.clone(),
            server_id_filter: cfg.server_id_filter,
            include_busy: false,
        };
        let found = discover_servers(&query)
            .map_err(|e| format!("discovery failed on port {}: {e}", cfg.discovery_port))?;
        let first = found
            .into_iter()
            .next()
            .ok_or_else(|| "no compatible SnailXR server discovered before timeout".to_string())?;
        let ctrl = first.control_addr;
        let rt = cfg.realtime_addr.unwrap_or(first.realtime_addr);
        discovered = Some(first);
        (ctrl, rt)
    } else {
        let rt = cfg.realtime_addr.unwrap_or_else(|| {
            SocketAddr::new(
                cfg.control_addr.ip(),
                cfg.control_addr.port().saturating_add(1),
            )
        });
        (cfg.control_addr, rt)
    };

    // 2. Bind local UDP transport.
    let bind_addr = SocketAddr::new(cfg.bind_ip, cfg.local_udp_port);
    let mut udp = UdpTransport::bind(bind_addr, LAN_DATAGRAM_BYTES)
        .map_err(|e| format!("bind UDP socket on {bind_addr} failed: {e}"))?;
    let _ = udp.apply_tuning(SocketTuning::pcvr_headset());
    let local_udp_port = udp
        .local_address()
        .map_err(|e| format!("read UDP local addr failed: {e}"))?
        .port();

    // 3. Handshake over TCP control stream (with downgrade fallback retry).
    let capabilities = build_capabilities(cfg);
    let (mut tcp, negotiated_version, negotiated_features, session_id) =
        perform_handshake(control_addr, &capabilities, cfg)?;

    if !cfg.quiet {
        eprintln!(
            "[headset-sim] connected {} -> session={:032x} v{}.{} features=0x{:x} udp_local={} -> udp_remote={}",
            control_addr,
            session_id.get(),
            negotiated_version.major,
            negotiated_version.minor,
            negotiated_features.bits(),
            local_udp_port,
            realtime_target
        );
    }

    // 4. Optional output helpers (recorder, CSV, preview, stdin REPL).
    let mut recorder = match &cfg.record_path {
        Some(path) => Some(StreamRecorder::create(path, !cfg.record_before_keyframe)?),
        None => None,
    };
    let mut csv_writer = match &cfg.csv_path {
        Some(path) => Some(FrameCsvWriter::create(path)?),
        None => None,
    };
    let mut preview = if cfg.preview {
        Some(LivePreview::spawn(
            cfg.preview_cmd.as_deref(),
            cfg.max_refresh_millihz.unwrap_or(90_000) / 1000,
        )?)
    } else {
        None
    };
    let repl_rx = if cfg.interactive {
        eprintln!("{REPL_HELP_TEXT}");
        Some(spawn_stdin_reader())
    } else {
        None
    };

    // 5. Runtime loop state.
    let sync_slack_ns = 12_000_000_u64.max(cfg.impairment.jitter_ms.saturating_mul(1_500_000));
    let sync_cfg = ClockSyncConfig::new(16, 4, DurationNs::new(sync_slack_ns))
        .map_err(|e| format!("clock sync config error: {e}"))?;
    let mut sync_estimator = ClockSyncEstimator::new(ClockDomain::Headset, sync_cfg);
    let mut clock_mapper: Option<ClockMapper> = None;
    let mut sync_sequence: u32 = 0;
    let mut ctrl_sequence: u32 = 1;
    let mut udp_sequence: u32 = 1;
    let mut feedback_sequence: u32 = 0;

    let mut generator = TrackingGenerator::new(cfg.motion, cfg.input, cfg.controllers);
    let mut assembler = VideoAssembler::new();
    let mut tracker = VideoPacketTracker::default();
    let mut validator = BitstreamValidator::new();
    let mut impairment = LinkImpairment::new(cfg.impairment.clone());
    let mut ssw_sim = SswSimState::new(cfg.ssw_mode);
    ssw_sim.enabled = !cfg.disable_ssw
        && capability_negotiated(
            negotiated_version,
            negotiated_features,
            CapabilityFlags::SSW_V1,
        );

    let mut queue_window = DelayWindow::new(512);
    let mut assembly_window = DelayWindow::new(512);
    let mut e2e_window = DelayWindow::new(512);

    let start = Instant::now();
    let tracking_interval = Duration::from_nanos(1_000_000_000 / u64::from(cfg.tracking_hz.max(1)));
    let horizon_ns = cfg
        .horizon_ms
        .unwrap_or(match cfg.profile {
            SimProfile::Pcvr | SimProfile::Auto => 105,
            SimProfile::Synthetic | SimProfile::TrackingOnly => 25,
        })
        .saturating_mul(1_000_000)
        .max(10_000_000);

    let mut next_sync = start;
    let mut next_heartbeat = start;
    let mut next_tracking = start;
    let mut next_feedback = start + Duration::from_millis(150);
    let mut next_vsync = start;
    let mut next_ssw_telemetry = start + Duration::from_secs(1);
    let mut next_mic = start + Duration::from_millis(20);
    let mut vsync_hz: u64 = u64::from(cfg.max_refresh_millihz.unwrap_or(90_000) / 1000).max(30);

    let mut active_stream_id: Option<StreamId> = None;
    let mut active_codec = CodecId::AVC;
    let mut active_config_revision: u32 = 1;
    let mut last_keyframe_req_at: Option<Instant> = None;
    let mut last_good_frame = FrameId::new(0);

    let mut recenter_done = false;
    let mut initial_settings_sent = false;
    let mut pending_set_commands: Vec<String> = cfg.set_settings.clone();
    let mut pending_source_select = cfg.select_source.clone();

    let mut stream_starts = 0u64;
    let mut stream_stops = 0u64;
    let mut last_stream: Option<ObservedStreamConfig> = None;
    let mut tracking_sent = 0u64;
    let mut heartbeats_sent = 0u64;
    let mut haptics_received = 0u64;
    let mut feedback_sent = 0u64;
    let mut keyframe_requests_sent = 0u64;
    let mut settings_snapshots_received = 0u64;
    let mut latest_settings_revision: Option<u32> = None;
    let mut settings_updates_sent = 0u64;
    let mut settings_updates_accepted = 0u64;
    let mut settings_updates_rejected = 0u64;
    let mut desktop_sources: Vec<CachedDesktopSource> = Vec::new();
    let mut source_selects_sent = 0u64;
    let mut audio_packets_received = 0u64;
    let mut mic_packets_sent = 0u64;
    let mut mic_sequence = 0u32;
    let mut mic_sample_index = 0u64;
    let mut desktop_overlay_updates_sent = 0u64;
    let mut desktop_overlay_seq = 0u32;
    let mut desktop_overlay_stage = 0u8;
    let mut desktop_overlay_udp_seq = 0u32;
    let mut server_bye_received = false;
    let mut tcp_closed = false;
    let mut client_bye_sent = false;
    let mut decode_queue: VecDeque<(Instant, CompletedFrame, u64)> = VecDeque::new();
    let mut decode_busy_until: Option<Instant> = None;

    let mut udp_rx_buf = [0u8; LAN_DATAGRAM_BYTES];
    let mut tx_buf = [0u8; MAX_RELIABLE_MESSAGE_BYTES];
    let mut ready_packets = Vec::with_capacity(64);
    let mut user_quit = false;

    loop {
        let now_instant = Instant::now();
        let elapsed = now_instant.duration_since(start);
        if elapsed >= cfg.duration || user_quit || server_bye_received || tcp_closed {
            break;
        }
        if let Some(limit) = cfg.max_frames {
            if assembler.report().frames_completed >= limit && decode_queue.is_empty() {
                break;
            }
        }

        // Drain any non-blocking simulated decode frames whose decode delay has elapsed.
        while let Some((ready_at, _, _)) = decode_queue.front() {
            if now_instant < *ready_at {
                break;
            }
            if let Some((_, frame, queue_delay_ns)) = decode_queue.pop_front() {
                let decoded_ns = clock.now().unwrap_or(frame.completed_at_ns);
                handle_completed_frame(
                    &frame,
                    decoded_ns,
                    session_id,
                    queue_delay_ns,
                    clock_mapper.as_ref(),
                    &clock,
                    &mut validator,
                    &mut recorder,
                    &mut preview,
                    &mut csv_writer,
                    &mut ssw_sim,
                    &mut queue_window,
                    &mut assembly_window,
                    &mut e2e_window,
                )?;
            }
        }

        if let Some(rec_ms) = cfg.recenter_at_ms {
            if !recenter_done && elapsed.as_millis() as u64 >= rec_ms {
                recenter_done = true;
                generator.trigger_recenter();
            }
        }

        // Send initial v0.7 SettingsQuery once connected (if SETTINGS_V1 negotiated).
        let can_settings = capability_negotiated(
            negotiated_version,
            negotiated_features,
            CapabilityFlags::SETTINGS_V1,
        );
        if !initial_settings_sent && can_settings {
            initial_settings_sent = true;
            if cfg.query_settings || !pending_set_commands.is_empty() {
                ctrl_sequence = ctrl_sequence.wrapping_add(1);
                let _ = send_control_message(
                    &mut tcp,
                    negotiated_version,
                    session_id,
                    &Message::SettingsQuery(SettingsQuery {
                        sequence: Sequence::new(ctrl_sequence),
                    }),
                    &mut tx_buf,
                );
            }
        }
        if !pending_set_commands.is_empty()
            && can_settings
            && (latest_settings_revision.is_some() || !cfg.query_settings)
        {
            if let Some(base_rev) = latest_settings_revision {
                let exprs = std::mem::take(&mut pending_set_commands);
                let mut changes: Vec<SettingEntry> = Vec::with_capacity(exprs.len());
                for expr in exprs {
                    changes.push(parse_setting_assignment(&expr)?);
                }
                if !changes.is_empty() {
                    ctrl_sequence = ctrl_sequence.wrapping_add(1);
                    let upd = Message::SettingsUpdate(SettingsUpdate {
                        sequence: Sequence::new(ctrl_sequence),
                        base_revision: base_rev,
                        changes: WireList::new(&changes),
                    });
                    send_control_message(
                        &mut tcp,
                        negotiated_version,
                        session_id,
                        &upd,
                        &mut tx_buf,
                    )?;
                    settings_updates_sent = settings_updates_sent.saturating_add(1);
                }
            }
        }

        // Interactive stdin commands.
        if let Some(ref rx) = repl_rx {
            while let Ok(item) = rx.try_recv() {
                match item {
                    Ok(ReplCommand::Help) => eprintln!("{REPL_HELP_TEXT}"),
                    Ok(ReplCommand::Status) => {
                        eprintln!(
                            "frames={} keyframes={} fec_rec={} tracking={} q_p50={:?}us ssw_fields={}",
                            assembler.report().frames_completed,
                            assembler.report().keyframes_completed,
                            assembler.report().fec_shards_recovered,
                            tracking_sent,
                            queue_window.summary().p50_us,
                            ssw_sim.summary().fields_decoded,
                        );
                    }
                    Ok(ReplCommand::Recenter) => {
                        let gen = generator.trigger_recenter();
                        eprintln!("[repl] recenter -> generation={gen}");
                    }
                    Ok(ReplCommand::SetMotion(m)) => {
                        generator.pattern = m;
                        eprintln!("[repl] motion={}", m.as_str());
                    }
                    Ok(ReplCommand::SetInput(i)) => {
                        generator.input_pattern = i;
                        eprintln!("[repl] input={}", i.as_str());
                    }
                    Ok(ReplCommand::ButtonPulse {
                        controller,
                        mask,
                        trigger,
                        grip,
                    }) => {
                        generator.pulse_controller_input(
                            controller,
                            mask,
                            trigger,
                            grip,
                            [0.0, 0.0],
                            12,
                        );
                    }
                    Ok(ReplCommand::PauseMotion(p)) => generator.paused = p,
                    Ok(ReplCommand::QuerySettings) => {
                        if can_settings {
                            ctrl_sequence = ctrl_sequence.wrapping_add(1);
                            let _ = send_control_message(
                                &mut tcp,
                                negotiated_version,
                                session_id,
                                &Message::SettingsQuery(SettingsQuery {
                                    sequence: Sequence::new(ctrl_sequence),
                                }),
                                &mut tx_buf,
                            );
                        }
                    }
                    Ok(ReplCommand::SetSetting(expr)) => {
                        if can_settings {
                            match parse_setting_assignment(&expr) {
                                Ok(entry) => {
                                    if let Some(base_rev) = latest_settings_revision {
                                        ctrl_sequence = ctrl_sequence.wrapping_add(1);
                                        let entries = [entry];
                                        let upd = Message::SettingsUpdate(SettingsUpdate {
                                            sequence: Sequence::new(ctrl_sequence),
                                            base_revision: base_rev,
                                            changes: WireList::new(&entries),
                                        });
                                        if send_control_message(
                                            &mut tcp,
                                            negotiated_version,
                                            session_id,
                                            &upd,
                                            &mut tx_buf,
                                        )
                                        .is_ok()
                                        {
                                            settings_updates_sent =
                                                settings_updates_sent.saturating_add(1);
                                        }
                                    } else {
                                        pending_set_commands.push(expr);
                                        ctrl_sequence = ctrl_sequence.wrapping_add(1);
                                        let _ = send_control_message(
                                            &mut tcp,
                                            negotiated_version,
                                            session_id,
                                            &Message::SettingsQuery(SettingsQuery {
                                                sequence: Sequence::new(ctrl_sequence),
                                            }),
                                            &mut tx_buf,
                                        );
                                    }
                                }
                                Err(e) => eprintln!("[repl] {e}"),
                            }
                        }
                    }
                    Ok(ReplCommand::ListSources) => {
                        if desktop_sources.is_empty() {
                            eprintln!("[repl] no SourceList received yet");
                        } else {
                            for s in &desktop_sources {
                                eprintln!(
                                    "  source id={} name='{}' kind={:?} {}x{}@{:.1}Hz",
                                    s.id,
                                    s.name,
                                    s.kind,
                                    s.width,
                                    s.height,
                                    s.refresh_millihz as f64 / 1000.0
                                );
                            }
                        }
                    }
                    Ok(ReplCommand::SelectSource(target)) => {
                        pending_source_select = Some(target);
                    }
                    Ok(ReplCommand::SetLossPct(pct)) => {
                        impairment.set_loss_pct(pct);
                    }
                    Ok(ReplCommand::SetReadMbps(m)) => {
                        impairment.set_read_mbps(m);
                    }
                    Ok(ReplCommand::SetDelayMs(d)) => {
                        impairment.set_delay_ms(d);
                    }
                    Ok(ReplCommand::Quit) => {
                        user_quit = true;
                        break;
                    }
                    Err(e) => eprintln!("[repl] error: {e}"),
                }
            }
        }

        let now_ns = clock
            .now()
            .map_err(|e| format!("monotonic clock read failed: {e:?}"))?;

        // Clock sync probes (fast initial 4 probes every 20ms, then every 500ms).
        if now_instant >= next_sync {
            sync_sequence = sync_sequence.wrapping_add(1);
            let req = Message::ClockSyncRequest(ClockSyncRequest {
                sequence: Sequence::new(sync_sequence),
                t1: now_ns,
            });
            udp_sequence = udp_sequence.wrapping_add(1);
            let _ = send_udp_message(
                &mut udp,
                realtime_target,
                negotiated_version,
                session_id,
                now_ns,
                Channel::ClockSync,
                udp_sequence,
                &req,
                &mut tx_buf,
            );
            let interval = if sync_estimator.accepted_samples() < 4 {
                Duration::from_millis(20)
            } else {
                Duration::from_millis(500)
            };
            next_sync = now_instant + interval;
        }

        // Periodic UDP heartbeat.
        if now_instant >= next_heartbeat {
            udp_sequence = udp_sequence.wrapping_add(1);
            let hb = Message::Heartbeat(Heartbeat {
                sequence: Sequence::new(udp_sequence),
                local_time: now_ns,
            });
            let _ = send_udp_message(
                &mut udp,
                realtime_target,
                negotiated_version,
                session_id,
                now_ns,
                Channel::Control,
                udp_sequence,
                &hb,
                &mut tx_buf,
            );
            heartbeats_sent = heartbeats_sent.saturating_add(1);
            next_heartbeat = now_instant + Duration::from_millis(250);
        }

        // Tracking generation at configured Hz.
        if now_instant >= next_tracking {
            let pose_time = TimestampNs::new(
                ClockDomain::Headset,
                now_ns.as_nanos().saturating_add(2_000_000),
            );
            let target_display_time = TimestampNs::new(
                ClockDomain::Headset,
                now_ns.as_nanos().saturating_add(horizon_ns),
            );
            let include_gen = negotiated_version.minor >= 4;
            let sample = generator.next_sample(now_ns, pose_time, target_display_time, include_gen);
            let seq_u32 = sample.sequence.get();
            let msg = Message::Tracking(sample);
            if send_udp_message(
                &mut udp,
                realtime_target,
                negotiated_version,
                session_id,
                now_ns,
                Channel::Tracking,
                seq_u32,
                &msg,
                &mut tx_buf,
            )
            .is_ok()
            {
                tracking_sent = tracking_sent.saturating_add(1);
            }
            next_tracking += tracking_interval;
            if next_tracking + tracking_interval < now_instant {
                next_tracking = now_instant + tracking_interval;
            }
        }

        // Receive TCP control messages (nonblocking).
        for _ in 0..16 {
            match tcp.try_receive() {
                Ok(ControlReceiveOutcome::Frame(frame)) => {
                    if let Ok(env) = decode_message(frame) {
                        match env.message {
                            Message::StreamStart(start_cfg) => {
                                stream_starts = stream_starts.saturating_add(1);
                                active_stream_id = Some(start_cfg.stream_id);
                                active_config_revision = start_cfg.config_revision;
                                active_codec = start_cfg.configuration.codec;
                                vsync_hz = u64::from(
                                    start_cfg.configuration.stream.refresh_rate_millihz() / 1000,
                                )
                                .max(30);
                                let content = match start_cfg.content {
                                    StreamContent::Immersive => "immersive".to_string(),
                                    StreamContent::Desktop { source_id } => {
                                        format!("desktop:{source_id}")
                                    }
                                };
                                last_stream = Some(ObservedStreamConfig {
                                    width: start_cfg.configuration.stream.width_pixels(),
                                    height: start_cfg.configuration.stream.height_pixels(),
                                    refresh_millihz: start_cfg
                                        .configuration
                                        .stream
                                        .refresh_rate_millihz(),
                                    codec: start_cfg.configuration.codec,
                                    view_layout: start_cfg.configuration.view_layout,
                                    bitrate_bps: start_cfg.configuration.stream.bitrate_bps(),
                                    content,
                                });
                                ctrl_sequence = ctrl_sequence.wrapping_add(1);
                                let ready = Message::StreamReady(StreamReady {
                                    sequence: Sequence::new(ctrl_sequence),
                                    stream_id: start_cfg.stream_id,
                                    config_revision: start_cfg.config_revision,
                                });
                                let _ = send_control_message(
                                    &mut tcp,
                                    negotiated_version,
                                    session_id,
                                    &ready,
                                    &mut tx_buf,
                                );
                            }
                            Message::StreamStop(_) => {
                                stream_stops = stream_stops.saturating_add(1);
                            }
                            Message::HapticFeedback(_) => {
                                haptics_received = haptics_received.saturating_add(1);
                            }
                            Message::SettingsSnapshot(snap) => {
                                settings_snapshots_received =
                                    settings_snapshots_received.saturating_add(1);
                                latest_settings_revision = Some(snap.revision);
                                if !cfg.quiet {
                                    eprintln!(
                                        "[headset-sim] settings snapshot: {}",
                                        format_settings_snapshot(&snap)
                                    );
                                }
                            }
                            Message::SettingsResult(res) => {
                                latest_settings_revision = Some(res.revision);
                                for item in res.results.iter() {
                                    match item.outcome {
                                        SettingOutcome::Applied
                                        | SettingOutcome::RestartsStream
                                        | SettingOutcome::NextLaunch => {
                                            settings_updates_accepted =
                                                settings_updates_accepted.saturating_add(1);
                                        }
                                        SettingOutcome::Rejected(_)
                                        | SettingOutcome::Unsupported
                                        | SettingOutcome::Stale => {
                                            settings_updates_rejected =
                                                settings_updates_rejected.saturating_add(1);
                                        }
                                    }
                                }
                                if !cfg.quiet {
                                    eprintln!(
                                        "[headset-sim] settings update result: {}",
                                        format_settings_result(&res)
                                    );
                                }
                            }
                            Message::SourceList(list) => {
                                desktop_sources = list
                                    .sources
                                    .iter()
                                    .map(|s| CachedDesktopSource {
                                        id: s.id,
                                        name: s.name.to_string(),
                                        kind: s.kind,
                                        width: s.width,
                                        height: s.height,
                                        refresh_millihz: s.refresh_millihz,
                                    })
                                    .collect();
                                if !cfg.quiet {
                                    eprintln!(
                                        "[headset-sim] desktop sources received: {}",
                                        desktop_sources.len()
                                    );
                                }
                            }
                            Message::Disconnect(_) => {
                                server_bye_received = true;
                            }
                            _ => {}
                        }
                    }
                }
                Ok(ControlReceiveOutcome::WouldBlock) => break,
                Err(_) => {
                    tcp_closed = true;
                    break;
                }
            }
        }

        // Send deferred SourceSelect once SourceList or DESKTOP_V1 is ready.
        if let Some(target) = pending_source_select.clone() {
            if capability_negotiated(
                negotiated_version,
                negotiated_features,
                CapabilityFlags::DESKTOP_V1,
            ) && negotiated_version.minor >= SETTINGS_DESKTOP_MINOR
            {
                if let Some(sid) = resolve_source_id(&target, &desktop_sources) {
                    ctrl_sequence = ctrl_sequence.wrapping_add(1);
                    let msg = Message::SourceSelect(SourceSelect {
                        sequence: Sequence::new(ctrl_sequence),
                        source_id: sid,
                    });
                    if send_control_message(
                        &mut tcp,
                        negotiated_version,
                        session_id,
                        &msg,
                        &mut tx_buf,
                    )
                    .is_ok()
                    {
                        source_selects_sent = source_selects_sent.saturating_add(1);
                        pending_source_select = None;
                    }
                }
            } else {
                pending_source_select = None;
            }
        }

        // Drain UDP datagrams into impairment buffer.
        for _ in 0..128 {
            match udp.try_receive_from(&mut udp_rx_buf) {
                Ok(ReceiveOutcome::Received { bytes, .. }) => {
                    impairment.ingest(now_ns.as_nanos(), udp_rx_buf[..bytes].to_vec());
                }
                Ok(ReceiveOutcome::WouldBlock) => break,
                Err(_) => break,
            }
        }

        ready_packets.clear();
        impairment.drain_ready(now_ns.as_nanos(), &mut ready_packets);
        for (queue_delay_ns, raw_datagram) in ready_packets.drain(..) {
            let Ok(env) = decode_message(&raw_datagram) else {
                continue;
            };
            if env.session_id != session_id {
                continue;
            }
            match env.message {
                Message::ClockSyncResponse(resp) => {
                    let rx_ns = clock.now().unwrap_or(now_ns);
                    udp_sequence = udp_sequence.wrapping_add(1);
                    let complete = Message::ClockSyncComplete(ClockSyncComplete {
                        sequence: resp.sequence,
                        t1: resp.t1,
                        t2: resp.t2,
                        t3: resp.t3,
                        t4: rx_ns,
                    });
                    let _ = send_udp_message(
                        &mut udp,
                        realtime_target,
                        negotiated_version,
                        session_id,
                        rx_ns,
                        Channel::ClockSync,
                        udp_sequence,
                        &complete,
                        &mut tx_buf,
                    );
                    if let Ok(sample) = ClockSyncSample::new(resp.t1, resp.t2, resp.t3, rx_ns) {
                        if sync_estimator.observe(sample, rx_ns).is_ok() {
                            if let Some(estimate) = sync_estimator.estimate() {
                                if let Ok(mapper) = ClockMapper::new(
                                    session_id,
                                    estimate,
                                    DurationNs::new(30_000_000_000),
                                ) {
                                    clock_mapper = Some(mapper);
                                }
                            }
                        }
                    }
                }
                Message::HapticFeedback(_) => {
                    haptics_received = haptics_received.saturating_add(1);
                }
                Message::AudioPacket(pkt) if pkt.direction == AudioDirection::Downlink => {
                    audio_packets_received = audio_packets_received.saturating_add(1);
                }
                Message::MotionFieldChunk(chunk) => {
                    ssw_sim.on_motion_chunk(&chunk, now_ns);
                }
                Message::Video(pkt) => {
                    tracker.note_packet(
                        pkt.metadata.frame_id.get(),
                        pkt.packet_index,
                        pkt.packet_count,
                    );
                    let before_drops = assembler.report().frames_dropped_incomplete;
                    let completed = assembler.push_legacy(&pkt, active_codec, now_ns);
                    if assembler.report().frames_dropped_incomplete > before_drops {
                        maybe_request_keyframe(
                            &mut tcp,
                            negotiated_version,
                            session_id,
                            active_stream_id,
                            last_good_frame,
                            &mut ctrl_sequence,
                            &mut last_keyframe_req_at,
                            &mut keyframe_requests_sent,
                            &mut tx_buf,
                        );
                    }
                    if let Some(frame) = completed {
                        last_good_frame = frame.frame_id;
                        if cfg.decode_ms > 0 {
                            let start_at = decode_busy_until
                                .filter(|&t| t > now_instant)
                                .unwrap_or(now_instant);
                            let ready_at = start_at + Duration::from_millis(cfg.decode_ms);
                            decode_busy_until = Some(ready_at);
                            decode_queue.push_back((ready_at, frame, queue_delay_ns));
                        } else {
                            handle_completed_frame(
                                &frame,
                                frame.completed_at_ns,
                                session_id,
                                queue_delay_ns,
                                clock_mapper.as_ref(),
                                &clock,
                                &mut validator,
                                &mut recorder,
                                &mut preview,
                                &mut csv_writer,
                                &mut ssw_sim,
                                &mut queue_window,
                                &mut assembly_window,
                                &mut e2e_window,
                            )?;
                        }
                    }
                }
                Message::VideoShard(pkt) => {
                    if pkt.shard_index < pkt.data_shards {
                        tracker.note_packet(pkt.frame_id.get(), pkt.shard_index, pkt.data_shards);
                    }
                    let before_drops = assembler.report().frames_dropped_incomplete;
                    let completed = assembler.push_shard(&pkt, active_codec, now_ns);
                    if assembler.report().frames_dropped_incomplete > before_drops {
                        maybe_request_keyframe(
                            &mut tcp,
                            negotiated_version,
                            session_id,
                            active_stream_id,
                            last_good_frame,
                            &mut ctrl_sequence,
                            &mut last_keyframe_req_at,
                            &mut keyframe_requests_sent,
                            &mut tx_buf,
                        );
                    }
                    if let Some(frame) = completed {
                        last_good_frame = frame.frame_id;
                        if cfg.decode_ms > 0 {
                            let start_at = decode_busy_until
                                .filter(|&t| t > now_instant)
                                .unwrap_or(now_instant);
                            let ready_at = start_at + Duration::from_millis(cfg.decode_ms);
                            decode_busy_until = Some(ready_at);
                            decode_queue.push_back((ready_at, frame, queue_delay_ns));
                        } else {
                            handle_completed_frame(
                                &frame,
                                frame.completed_at_ns,
                                session_id,
                                queue_delay_ns,
                                clock_mapper.as_ref(),
                                &clock,
                                &mut validator,
                                &mut recorder,
                                &mut preview,
                                &mut csv_writer,
                                &mut ssw_sim,
                                &mut queue_window,
                                &mut assembly_window,
                                &mut e2e_window,
                            )?;
                        }
                    }
                }
                _ => {}
            }
        }

        // Simulated SSW vsync ticks and v0.8 SswTelemetry (sent over UDP Telemetry channel).
        if now_instant >= next_vsync {
            let _ = ssw_sim.tick_vsync(
                active_config_revision,
                generator.reference_space_generation,
                now_ns.as_nanos(),
            );
            next_vsync = now_instant + Duration::from_nanos(1_000_000_000 / vsync_hz);
        }
        if ssw_sim.enabled
            && negotiated_version.minor >= SSW_MINOR
            && now_instant >= next_ssw_telemetry
        {
            let tel = ssw_sim.build_telemetry();
            udp_sequence = udp_sequence.wrapping_add(1);
            let _ = send_udp_message(
                &mut udp,
                realtime_target,
                negotiated_version,
                session_id,
                now_ns,
                Channel::Telemetry,
                udp_sequence,
                &Message::SswTelemetry(tel),
                &mut tx_buf,
            );
            next_ssw_telemetry = now_instant + Duration::from_secs(1);
        }

        // Optional v0.9 uplink microphone synthetic sine wave (48 kHz mono PCM16, 5 ms frames).
        if let Some(tone_hz) = cfg.mic_tone_hz {
            if capability_negotiated(
                negotiated_version,
                negotiated_features,
                CapabilityFlags::MIC_V1,
            ) && now_instant >= next_mic
            {
                let mut pcm = [0u8; DEFAULT_AUDIO_FRAME_SAMPLES as usize * 2];
                let step =
                    2.0 * std::f64::consts::PI * f64::from(tone_hz) / f64::from(DEFAULT_AUDIO_SAMPLE_RATE_HZ);
                for sample_i in 0..usize::from(DEFAULT_AUDIO_FRAME_SAMPLES) {
                    let phase = (mic_sample_index as f64) * step;
                    mic_sample_index = mic_sample_index.wrapping_add(1);
                    let s = (phase.sin() * 12_000.0).round() as i16;
                    let le = s.to_le_bytes();
                    pcm[sample_i * 2] = le[0];
                    pcm[sample_i * 2 + 1] = le[1];
                }
                mic_sequence = mic_sequence.wrapping_add(1);
                let pkt = Message::AudioPacket(AudioPacket {
                    sequence: Sequence::new(mic_sequence),
                    stream_id: active_stream_id
                        .unwrap_or_else(|| StreamId::new(1).expect("nonzero stream id")),
                    direction: AudioDirection::UplinkMic,
                    codec: AudioCodecId::PcmS16Le,
                    channels: 1,
                    sample_rate_hz: DEFAULT_AUDIO_SAMPLE_RATE_HZ,
                    frame_samples: DEFAULT_AUDIO_FRAME_SAMPLES,
                    payload: &pcm,
                });
                if send_udp_message(
                    &mut udp,
                    realtime_target,
                    negotiated_version,
                    session_id,
                    now_ns,
                    Channel::Telemetry,
                    mic_sequence,
                    &pkt,
                    &mut tx_buf,
                )
                .is_ok()
                {
                    mic_packets_sent = mic_packets_sent.saturating_add(1);
                }
                next_mic = now_instant + Duration::from_millis(5);
            }
        }

        // Optional v0.9 DesktopOverlay lifecycle exercise (TCP open -> UDP move -> TCP close -> stale UDP).
        if cfg.desktop_overlay_test
            && capability_negotiated(
                negotiated_version,
                negotiated_features,
                CapabilityFlags::DESKTOP_OVERLAY_V1,
            )
        {
            let elapsed_ms = elapsed.as_millis() as u64;
            if desktop_overlay_stage == 0 && elapsed_ms >= 80 {
                desktop_overlay_seq = desktop_overlay_seq.wrapping_add(1);
                let open = Message::DesktopOverlay(DesktopOverlay {
                    sequence: Sequence::new(desktop_overlay_seq),
                    source_id: 0,
                    visible: true,
                    position: [0.0, 1.5, -1.4],
                    orientation: [0.0, 0.0, 0.0, 1.0],
                    size: [1.4, 0.7875],
                });
                if send_control_message(&mut tcp, negotiated_version, session_id, &open, &mut tx_buf)
                    .is_ok()
                {
                    desktop_overlay_updates_sent = desktop_overlay_updates_sent.saturating_add(1);
                    desktop_overlay_stage = 1;
                    // Exercise KEYBOARD_V1 while the in-VR desktop overlay is visible.
                    if capability_negotiated(
                        negotiated_version,
                        negotiated_features,
                        CapabilityFlags::KEYBOARD_V1,
                    ) {
                        for (offset, (key, pressed)) in
                            [(42_u16, true), (30, true), (30, false), (42, false)]
                                .into_iter()
                                .enumerate()
                        {
                            let key_msg = Message::KeyEvent(KeyEvent {
                                sequence: Sequence::new(100 + offset as u32),
                                key,
                                pressed,
                            });
                            let _ = send_control_message(
                                &mut tcp,
                                negotiated_version,
                                session_id,
                                &key_msg,
                                &mut tx_buf,
                            );
                        }
                    }
                }
            } else if desktop_overlay_stage == 1 && elapsed_ms >= 200 {
                desktop_overlay_seq = desktop_overlay_seq.wrapping_add(1);
                desktop_overlay_udp_seq = desktop_overlay_seq;
                let moved = Message::DesktopOverlay(DesktopOverlay {
                    sequence: Sequence::new(desktop_overlay_seq),
                    source_id: 0,
                    visible: true,
                    position: [0.35, 1.5, -1.35],
                    orientation: [0.0, 0.0, 0.0, 1.0],
                    size: [1.5, 0.84375],
                });
                if send_udp_message(
                    &mut udp,
                    realtime_target,
                    negotiated_version,
                    session_id,
                    now_ns,
                    Channel::Telemetry,
                    desktop_overlay_seq,
                    &moved,
                    &mut tx_buf,
                )
                .is_ok()
                {
                    desktop_overlay_updates_sent = desktop_overlay_updates_sent.saturating_add(1);
                    desktop_overlay_stage = 2;
                }
            } else if desktop_overlay_stage == 2 && elapsed_ms >= 340 {
                desktop_overlay_seq = desktop_overlay_seq.wrapping_add(1);
                let closed = Message::DesktopOverlay(DesktopOverlay {
                    sequence: Sequence::new(desktop_overlay_seq),
                    source_id: 0,
                    visible: false,
                    position: [0.35, 1.5, -1.35],
                    orientation: [0.0, 0.0, 0.0, 1.0],
                    size: [1.5, 0.84375],
                });
                if send_control_message(&mut tcp, negotiated_version, session_id, &closed, &mut tx_buf)
                    .is_ok()
                {
                    desktop_overlay_updates_sent = desktop_overlay_updates_sent.saturating_add(1);
                    desktop_overlay_stage = 3;
                }
            } else if desktop_overlay_stage == 3 && elapsed_ms >= 440 {
                // Deliberately send a stale older-sequence UDP drag datagram after TCP close;
                // a sequence-checking server must reject it and keep the overlay closed.
                let stale = Message::DesktopOverlay(DesktopOverlay {
                    sequence: Sequence::new(desktop_overlay_udp_seq),
                    source_id: 0,
                    visible: true,
                    position: [0.9, 1.5, -1.35],
                    orientation: [0.0, 0.0, 0.0, 1.0],
                    size: [1.5, 0.84375],
                });
                let _ = send_udp_message(
                    &mut udp,
                    realtime_target,
                    negotiated_version,
                    session_id,
                    now_ns,
                    Channel::Telemetry,
                    desktop_overlay_udp_seq,
                    &stale,
                    &mut tx_buf,
                );
                desktop_overlay_updates_sent = desktop_overlay_updates_sent.saturating_add(1);
                desktop_overlay_stage = 4;
            }
        }

        // Periodic VideoFeedback for ABR / FEC policies.
        if now_instant >= next_feedback {
            if let Some(stream_id) = active_stream_id {
                feedback_sequence = feedback_sequence.wrapping_add(1);
                let fb = Message::VideoFeedback(VideoFeedback {
                    sequence: Sequence::new(feedback_sequence),
                    stream_id,
                    observed_time: now_ns,
                    expected_packets: tracker.total_expected(),
                    received_packets: tracker.total_received(),
                    packet_shortfall: tracker.total_shortfall(),
                    duplicate_packets: u32::try_from(assembler.report().duplicate_packets)
                        .unwrap_or(u32::MAX),
                    reordered_packets: 0,
                    completed_frames: assembler.report().frames_completed,
                    dropped_frames: assembler.report().frames_dropped_incomplete,
                    maximum_sequence_gap: tracker.max_seq_gap(),
                });
                udp_sequence = udp_sequence.wrapping_add(1);
                if send_udp_message(
                    &mut udp,
                    realtime_target,
                    negotiated_version,
                    session_id,
                    now_ns,
                    Channel::Telemetry,
                    udp_sequence,
                    &fb,
                    &mut tx_buf,
                )
                .is_ok()
                {
                    feedback_sent = feedback_sent.saturating_add(1);
                }
            }
            next_feedback = now_instant + Duration::from_millis(100);
        }

        let _ = udp.poll_readable(Duration::from_millis(2));
    }

    // Flush any remaining queued decode frames without blocking so recordings stay complete.
    while let Some((_, frame, queue_delay_ns)) = decode_queue.pop_front() {
        let decoded_ns = clock.now().unwrap_or(frame.completed_at_ns);
        handle_completed_frame(
            &frame,
            decoded_ns,
            session_id,
            queue_delay_ns,
            clock_mapper.as_ref(),
            &clock,
            &mut validator,
            &mut recorder,
            &mut preview,
            &mut csv_writer,
            &mut ssw_sim,
            &mut queue_window,
            &mut assembly_window,
            &mut e2e_window,
        )?;
    }

    if cfg.send_bye && !server_bye_received && !tcp_closed {
        ctrl_sequence = ctrl_sequence.wrapping_add(1);
        let bye = Message::Disconnect(Disconnect {
            sequence: Sequence::new(ctrl_sequence),
            reason: DisconnectReason::Requested,
        });
        if send_control_message(&mut tcp, negotiated_version, session_id, &bye, &mut tx_buf).is_ok()
        {
            client_bye_sent = true;
        }
    }

    let mut recording_frames = 0;
    let mut recording_bytes = 0;
    if let Some(ref mut rec) = recorder {
        rec.flush()?;
        recording_frames = rec.frames_written();
        recording_bytes = rec.bytes_written();
    }
    if let Some(ref mut csv) = csv_writer {
        csv.flush()?;
    }

    let ffprobe = if cfg.verify_ffprobe {
        if let Some(ref path) = cfg.record_path {
            Some(verify_with_ffprobe(path)?)
        } else {
            return Err("--verify-ffprobe requires --record <path>".to_string());
        }
    } else {
        None
    };

    let report = SimReport {
        discovered,
        negotiated_version,
        negotiated_features,
        session_id,
        elapsed_ms: start.elapsed().as_millis() as u64,
        stream_starts,
        stream_stops,
        last_stream,
        clock_synced: clock_mapper.is_some(),
        clock_samples: sync_estimator.retained_samples(),
        tracking_sent,
        recenter_count: generator.reference_space_generation.saturating_sub(1),
        heartbeats_sent,
        haptics_received,
        feedback_sent,
        keyframe_requests_sent,
        settings_snapshots_received,
        latest_settings_revision,
        settings_updates_sent,
        settings_updates_accepted,
        settings_updates_rejected,
        desktop_sources,
        source_selects_sent,
        audio_packets_received,
        mic_packets_sent,
        desktop_overlay_updates_sent,
        assembly: assembler.report().clone(),
        validation: validator.report,
        link: impairment.stats().clone(),
        ssw: ssw_sim.summary(),
        queueing_delay_us: queue_window.summary(),
        assembly_delay_us: assembly_window.summary(),
        encode_to_rx_us: e2e_window.summary(),
        recording_path: cfg.record_path.clone(),
        recording_frames,
        recording_bytes,
        ffprobe,
        server_bye_received,
        client_bye_sent,
    };

    verify_expectations(&report, &cfg.expectations)?;
    Ok(report)
}

#[allow(clippy::too_many_arguments)]
fn maybe_request_keyframe(
    tcp: &mut TcpControlStream,
    version: ProtocolVersion,
    session_id: SessionId,
    stream_id: Option<StreamId>,
    last_good_frame: FrameId,
    ctrl_seq: &mut u32,
    last_req_at: &mut Option<Instant>,
    sent_counter: &mut u64,
    tx_buf: &mut [u8],
) {
    let Some(sid) = stream_id else {
        return;
    };
    if last_req_at.is_some_and(|t| t.elapsed() < Duration::from_millis(80)) {
        return;
    }
    *ctrl_seq = ctrl_seq.wrapping_add(1);
    let req = Message::KeyframeRequest(KeyframeRequest {
        sequence: Sequence::new(*ctrl_seq),
        stream_id: sid,
        reason: KeyframeReason::FrameLoss,
        last_good_frame,
    });
    if send_control_message(tcp, version, session_id, &req, tx_buf).is_ok() {
        *last_req_at = Some(Instant::now());
        *sent_counter = sent_counter.saturating_add(1);
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_completed_frame(
    frame: &CompletedFrame,
    decoded_at_ns: TimestampNs,
    session_id: SessionId,
    queue_delay_ns: u64,
    mapper: Option<&ClockMapper>,
    clock: &MonotonicClock,
    validator: &mut BitstreamValidator,
    recorder: &mut Option<StreamRecorder>,
    preview: &mut Option<LivePreview>,
    csv: &mut Option<FrameCsvWriter>,
    ssw_sim: &mut SswSimState,
    queue_window: &mut DelayWindow,
    assembly_window: &mut DelayWindow,
    e2e_window: &mut DelayWindow,
) -> Result<(), String> {
    let (_valid, is_idr) = validator.validate(frame);
    if let Some(ref mut rec) = recorder {
        rec.write_frame(frame, is_idr)?;
    }
    if let Some(ref mut prev) = preview {
        prev.push_frame(frame, is_idr);
    }

    let assembly_us = frame
        .completed_at_ns
        .as_nanos()
        .saturating_sub(frame.first_packet_ns.as_nanos())
        / 1000;
    let queueing_us = queue_delay_ns / 1000;
    queue_window.observe(queueing_us);
    assembly_window.observe(assembly_us);

    let encode_to_rx_us = frame.metadata.and_then(|meta| {
        let m = mapper?;
        let now_hs = clock.now().unwrap_or(decoded_at_ns);
        let mapped_rx = m.headset_to_pc(session_id, decoded_at_ns, now_hs).ok()?;
        let diff_ns = mapped_rx.as_nanos() as i128 - meta.source_time.as_nanos() as i128;
        let us = (diff_ns / 1000) as i64;
        if us >= 0 {
            e2e_window.observe(us as u64);
        }
        Some(us)
    });

    let rev = frame.metadata.map(|m| m.config_revision).unwrap_or(1);
    let ref_gen = frame
        .metadata
        .map(|m| m.reference_space_generation)
        .unwrap_or(1);
    if let Some(ref mut w) = csv {
        w.write_row(&FrameCsvRow {
            frame_id: frame.frame_id.get(),
            codec: codec_name(frame.codec),
            keyframe: frame.flags.contains(FrameFlags::KEYFRAME) || is_idr,
            recovered_fec: frame.recovered_with_fec,
            fec_recovered_shards: frame.fec_recovered_shards,
            payload_bytes: frame.payload.len(),
            packet_count: frame.packet_count,
            assembly_us,
            queueing_us,
            encode_to_rx_us,
            metadata_present: frame.metadata.is_some(),
            config_revision: Some(rev),
        })?;
    }

    ssw_sim.on_completed_video_frame(
        frame.frame_id,
        decoded_at_ns,
        frame.flags.contains(FrameFlags::KEYFRAME) || is_idr,
        rev,
        ref_gen,
    );
    Ok(())
}

fn verify_expectations(r: &SimReport, exp: &SimExpectations) -> Result<(), String> {
    if let Some(min) = exp.min_frames {
        if r.assembly.frames_completed < min {
            return Err(format!(
                "expectation failed: completed frames {} < min_frames {min}",
                r.assembly.frames_completed
            ));
        }
    }
    if let Some(min) = exp.min_keyframes {
        if r.assembly.keyframes_completed < min {
            return Err(format!(
                "expectation failed: keyframes {} < min_keyframes {min}",
                r.assembly.keyframes_completed
            ));
        }
    }
    if let Some(min) = exp.min_tracking_samples {
        if r.tracking_sent < min {
            return Err(format!(
                "expectation failed: tracking_sent {} < min_tracking_samples {min}",
                r.tracking_sent
            ));
        }
    }
    if let Some(min) = exp.min_fec_recovered_shards {
        if r.assembly.fec_shards_recovered < min {
            return Err(format!(
                "expectation failed: fec_shards_recovered {} < min_fec_recovered_shards {min}",
                r.assembly.fec_shards_recovered
            ));
        }
    }
    if let Some(min) = exp.expect_ssw_fields {
        if r.ssw.fields_decoded < min {
            return Err(format!(
                "expectation failed: ssw_fields_decoded {} < expect_ssw_fields {min}",
                r.ssw.fields_decoded
            ));
        }
    }
    if let Some(min) = exp.expect_haptics {
        if r.haptics_received < min {
            return Err(format!(
                "expectation failed: haptics_received {} < expect_haptics {min}",
                r.haptics_received
            ));
        }
    }
    if let Some(min) = exp.expect_desktop_sources {
        if r.desktop_sources.len() < min {
            return Err(format!(
                "expectation failed: desktop_sources {} < expect_desktop_sources {min}",
                r.desktop_sources.len()
            ));
        }
    }
    if exp.expect_settings && r.settings_snapshots_received == 0 {
        return Err("expectation failed: expected >= 1 SettingsSnapshot, got 0".to_string());
    }
    if let Some(max) = exp.max_annexb_errors {
        if r.validation.invalid_annexb_frames > max {
            return Err(format!(
                "expectation failed: invalid_annexb_frames {} > max_annexb_errors {max} ({:?})",
                r.validation.invalid_annexb_frames, r.validation.last_error
            ));
        }
    }
    if let Some(minor) = exp.expect_protocol_minor {
        if r.negotiated_version.minor != minor {
            return Err(format!(
                "expectation failed: protocol minor {} != expected {minor}",
                r.negotiated_version.minor
            ));
        }
    }
    if exp.expect_clean_bye && !r.server_bye_received && !r.client_bye_sent {
        return Err(
            "expectation failed: neither Disconnect from server nor client completed".to_string(),
        );
    }
    if let Some(min) = exp.min_audio_packets {
        if r.audio_packets_received < min {
            return Err(format!(
                "expectation failed: audio_packets_received {} < min_audio_packets {min}",
                r.audio_packets_received
            ));
        }
    }
    if let Some(min) = exp.min_mic_packets_sent {
        if r.mic_packets_sent < min {
            return Err(format!(
                "expectation failed: mic_packets_sent {} < min_mic_packets_sent {min}",
                r.mic_packets_sent
            ));
        }
    }
    Ok(())
}

fn build_capabilities(cfg: &SimConfig) -> EndpointCapabilities {
    let codecs = if let Some(c) = cfg.codec_override {
        CodecSet::EMPTY.with(c)
    } else {
        match cfg.profile {
            SimProfile::Auto | SimProfile::Pcvr => CodecSet::EMPTY
                .with(CodecId::HEVC)
                .with(CodecId::AVC)
                .with(CodecId::SYNTHETIC_LAB),
            SimProfile::Synthetic => CodecSet::EMPTY
                .with(CodecId::AVC)
                .with(CodecId::HEVC)
                .with(CodecId::SYNTHETIC_LAB),
            SimProfile::TrackingOnly => CodecSet::EMPTY,
        }
    };

    let mut features = CapabilityFlags::HEAD_POSE
        .union(CapabilityFlags::PRIMARY_CONTROLLER_POSE)
        .union(CapabilityFlags::CONTROLLER_INPUT_SNAPSHOT);
    if !cfg.disable_fec {
        features = features
            .union(CapabilityFlags::COMPACT_VIDEO_FEC)
            .union(CapabilityFlags::INTERLEAVED_VIDEO_FEC);
    }
    if cfg.profile != SimProfile::TrackingOnly {
        features = features.union(CapabilityFlags::SETTINGS_V1);
        if !cfg.disable_desktop {
            features = features
                .union(CapabilityFlags::DESKTOP_V1)
                .union(CapabilityFlags::POINTER_V1)
                .union(CapabilityFlags::DESKTOP_OVERLAY_V1)
                .union(CapabilityFlags::KEYBOARD_V1);
        }
        if !cfg.disable_ssw {
            features = features.union(CapabilityFlags::SSW_V1);
        }
        if !cfg.disable_audio {
            features = features.union(CapabilityFlags::AUDIO_V1);
        }
        if !cfg.disable_mic {
            features = features.union(CapabilityFlags::MIC_V1);
        }
    }

    let limits = Capabilities::new(
        cfg.max_width.unwrap_or(4_096),
        cfg.max_height.unwrap_or(2_160),
        cfg.max_refresh_millihz.unwrap_or(120_000),
        cfg.max_bitrate_bps.unwrap_or(100_000_000),
    )
    .expect("capability bounds are nonzero");

    EndpointCapabilities {
        limits,
        codecs,
        features,
    }
}

fn perform_handshake(
    control_addr: SocketAddr,
    capabilities: &EndpointCapabilities,
    cfg: &SimConfig,
) -> Result<
    (
        TcpControlStream,
        ProtocolVersion,
        CapabilityFlags,
        SessionId,
    ),
    String,
> {
    let mut proposed = cfg.max_protocol.unwrap_or_else(current_version);
    let mut tx_buf = [0u8; MAX_RELIABLE_MESSAGE_BYTES];

    loop {
        let mut tcp = TcpControlStream::connect_timeout(
            control_addr,
            MAX_RELIABLE_MESSAGE_BYTES,
            Duration::from_secs(5),
        )
        .map_err(|e| format!("TCP connect to {control_addr} failed: {e}"))?;

        let hello = Message::ClientHello(ClientHello {
            sequence: Sequence::new(0),
            version: proposed,
            client_name: &cfg.device_name,
            capabilities: *capabilities,
        });
        send_control_message(&mut tcp, proposed, SessionId::new(0), &hello, &mut tx_buf)?;

        let deadline = Instant::now() + Duration::from_secs(3);
        let mut downgrade = false;
        while Instant::now() < deadline {
            match tcp.try_receive() {
                Ok(ControlReceiveOutcome::Frame(frame)) => {
                    let env = decode_message(frame)
                        .map_err(|e| format!("decode handshake reply failed: {e:?}"))?;
                    match env.message {
                        Message::ServerHello(sh) => {
                            if accepts_negotiated_version(proposed, sh.accepted_version) {
                                return Ok((
                                    tcp,
                                    sh.accepted_version,
                                    capabilities.features.intersection(sh.capabilities.features),
                                    sh.session_id,
                                ));
                            } else {
                                downgrade = true;
                                break;
                            }
                        }
                        Message::Disconnect(d) => {
                            return Err(format!(
                                "server rejected handshake with Disconnect({:?})",
                                d.reason
                            ));
                        }
                        _ => {}
                    }
                }
                Ok(ControlReceiveOutcome::WouldBlock) => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(_) => {
                    downgrade = true;
                    break;
                }
            }
        }

        if downgrade {
            if let Some(older) = next_older_proposal(proposed) {
                proposed = older;
                continue;
            }
        }
        return Err(format!(
            "handshake with {control_addr} failed after version negotiation down to {}.{}",
            proposed.major, proposed.minor
        ));
    }
}

fn send_control_message(
    tcp: &mut TcpControlStream,
    version: ProtocolVersion,
    session_id: SessionId,
    message: &Message<'_>,
    buf: &mut [u8],
) -> Result<(), String> {
    let env = Envelope {
        version,
        session_id,
        message: *message,
    };
    let len = encode_message(&env, buf).map_err(|e| format!("encode control msg failed: {e:?}"))?;
    let deadline = Instant::now() + Duration::from_millis(500);
    let mut outcome = tcp
        .try_send(&buf[..len])
        .map_err(|e| format!("TCP control send failed: {e}"))?;
    while outcome == ControlSendOutcome::Pending {
        if Instant::now() >= deadline {
            return Err("TCP control send timed out".to_string());
        }
        std::thread::sleep(Duration::from_millis(2));
        outcome = tcp
            .poll_flush()
            .map_err(|e| format!("TCP control flush failed: {e}"))?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn send_udp_message(
    udp: &mut UdpTransport,
    target: SocketAddr,
    version: ProtocolVersion,
    session_id: SessionId,
    timestamp: TimestampNs,
    channel: Channel,
    sequence: u32,
    message: &Message<'_>,
    buf: &mut [u8],
) -> io::Result<()> {
    let env = Envelope {
        version,
        session_id,
        message: *message,
    };
    let len = encode_message(&env, buf)
        .map_err(|e| io::Error::other(format!("encode UDP message failed: {e:?}")))?;
    let pkt = RealtimePacket {
        channel,
        session_id,
        frame_id: None,
        sequence,
        deadline: None,
        bytes: &buf[..len],
    };
    let _ = udp
        .try_send_to(pkt, target, timestamp)
        .map_err(|e| io::Error::other(format!("UDP send error: {e}")))?;
    Ok(())
}

fn resolve_source_id(target: &str, sources: &[CachedDesktopSource]) -> Option<u32> {
    if let Ok(raw_id) = target.parse::<u32>() {
        if raw_id != 0 {
            return Some(raw_id);
        }
    }
    let lower = target.to_ascii_lowercase();
    sources
        .iter()
        .find(|s| s.name.to_ascii_lowercase().contains(&lower))
        .map(|s| s.id)
}

const fn codec_name(c: CodecId) -> &'static str {
    match c {
        CodecId::AVC => "avc",
        CodecId::HEVC => "hevc",
        CodecId::SYNTHETIC_LAB => "synthetic",
        _ => "unknown",
    }
}
