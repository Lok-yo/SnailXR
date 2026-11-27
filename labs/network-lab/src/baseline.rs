//! Localhost/LAN baseline using TCP control and UDP realtime channels.

use std::error::Error;
use std::fmt;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener, UdpSocket};
use std::thread;
use std::time::{Duration, Instant};

use snail_core::{
    Capabilities, ClockDomain, DurationNs, FrameId, Pose, SessionId, StreamConfiguration,
    TimestampNs,
};
use snail_protocol::{
    decode_message, encode_message, CapabilityFlags, ClientHello, ClockSyncComplete,
    ClockSyncRequest, ClockSyncResponse, CodecId, CodecSet, Disconnect, DisconnectReason,
    EndpointCapabilities, Envelope, FrameFlags, FrameMetadata, Heartbeat, KeyframeReason,
    KeyframeRequest, Message, PoseFlags, ProtocolVersion, Sequence, ServerHello, StreamId,
    StreamProtocolConfiguration, StreamReady, StreamStart, StreamStop, StreamStopReason,
    TrackedPose, TrackingPacket, VideoFeedback, VideoPacket, ViewLayout, HEADER_LEN,
    MAX_CONTROL_PAYLOAD_BYTES, PROTOCOL_MAJOR, PROTOCOL_MINOR,
};
use snail_timing::{
    ClockMapper, ClockSyncConfig, ClockSyncEstimator, ClockSyncSample, MonotonicClock,
};
use snail_transport::{
    Channel, ControlReceiveOutcome, ControlSendOutcome, LatestValue, RealtimePacket,
    ReceiveOutcome, SendOutcome, TcpControlStream, TransportMetrics, UdpTransport,
};

use crate::flow::{AdaptivePacingController, AdaptivePacingReport, MAX_ADAPTIVE_PACING};
use crate::socket_diag::{SocketQueueReport, SocketQueueSampler};
use crate::traffic::{
    bind_sink, run_sink as run_competing_sink, run_source as run_competing_source,
    CompetingSinkReport, CompetingSourceReport, CompetingTrafficConfig,
};
use crate::video::{
    fragment_data_limit, AssemblerConfig, AssemblyMetrics, BoundedFrameAssembler,
    FragmentDisposition, VideoPacketizer, APPLICATION_DATAGRAM_LIMIT,
};

pub type LabResult<T> = Result<T, Box<dyn Error + Send + Sync>>;

pub const SYNC_PROBES: usize = 32;
const CONTROL_FRAME_LIMIT: usize = HEADER_LEN + MAX_CONTROL_PAYLOAD_BYTES;
const DATAGRAM_LIMIT: usize = APPLICATION_DATAGRAM_LIMIT;
const CONTROL_TIMEOUT: Duration = Duration::from_secs(5);
const DATAGRAM_TIMEOUT: Duration = Duration::from_millis(500);
const VIDEO_TIMEOUT: Duration = Duration::from_secs(5);
const SERVER_IDLE_AFTER_TRACKING: Duration = Duration::from_millis(250);
const SERVER_SESSION_TIMEOUT: Duration = Duration::from_secs(10);
const POLL_PAUSE: Duration = Duration::from_micros(200);
const VIDEO_PACKET_PACING: Duration = Duration::from_micros(100);
const VIDEO_FEEDBACK_PACKET_INTERVAL: u64 = 256;
const FINAL_FEEDBACK_TIMEOUT: Duration = Duration::from_millis(500);
const FINAL_FEEDBACK_COPIES: usize = 3;
const M4H_IMPAIRMENT_INTERVAL: u32 = 128;
const M4H_RECOVERY_PACING: Duration = Duration::from_micros(150);
const SESSION: SessionId = SessionId::new(0x5358_5200_0000_0000_0000_0000_0000_0001);
const VIDEO_CONFIG_REVISION: u32 = 1;
const VIDEO_STREAM_ID: StreamId = match StreamId::new(1) {
    Some(stream_id) => stream_id,
    None => panic!("one is a nonzero stream ID"),
};
const VIDEO_TARGET_LEAD: DurationNs = DurationNs::new(2_000_000_000);
const VIDEO_FRAME_INTERVAL: DurationNs = DurationNs::new(11_111_111);

/// Validated sustained-video parameters shared by both lab endpoints.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SoakConfig {
    /// Number of measured synthetic frames before the terminal marker.
    pub frame_count: u32,
    /// Encoded synthetic bytes in every measured frame.
    pub frame_bytes: usize,
    /// Delay after each admitted video datagram.
    pub packet_pacing: Duration,
}

impl SoakConfig {
    /// Creates a bounded M4 soak profile.
    pub fn new(frame_count: u32, frame_bytes: usize, pacing_microseconds: u64) -> LabResult<Self> {
        if frame_count == 0 || frame_count > 10_000 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "soak frame count must be in 1..=10000",
            )
            .into());
        }
        if frame_bytes == 0 || frame_bytes > 60 * 1024 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "soak frame size must be in 1..=61440 bytes",
            )
            .into());
        }
        if pacing_microseconds == 0 || pacing_microseconds > 10_000 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "soak pacing must be in 1..=10000 microseconds",
            )
            .into());
        }
        Ok(Self {
            frame_count,
            frame_bytes,
            packet_pacing: Duration::from_micros(pacing_microseconds),
        })
    }

    /// Conservative default suitable for a first Wi-Fi qualification run.
    pub fn m4_default() -> Self {
        Self::new(300, 16 * 1024, 100).expect("default soak constants are valid")
    }

    /// Long enough to observe M4-H impairment, response, and recovery windows.
    pub fn m4h_default() -> Self {
        Self::new(1_500, 16 * 1024, 100).expect("M4-H default constants are valid")
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum VideoProfile {
    ScriptedRecovery,
    Soak(SoakConfig),
    Adaptive(SoakConfig),
    ImpairedFixed(SoakConfig),
    ImpairedAdaptive(SoakConfig),
    CompetingFixed(SoakConfig, CompetingTrafficConfig),
    CompetingAdaptive(SoakConfig, CompetingTrafficConfig),
    #[cfg(test)]
    ControlStopFallback(SoakConfig),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PacketImpairment {
    None,
    M4hRateGate,
    #[cfg(test)]
    TerminalOnly,
}

impl PacketImpairment {
    fn omits(self, sequence: Sequence, packet_pacing: Duration, end_of_stream: bool) -> bool {
        match self {
            Self::None => false,
            Self::M4hRateGate => {
                !end_of_stream
                    && packet_pacing < M4H_RECOVERY_PACING
                    && sequence
                        .get()
                        .wrapping_add(1)
                        .is_multiple_of(M4H_IMPAIRMENT_INTERVAL)
            }
            #[cfg(test)]
            Self::TerminalOnly => end_of_stream,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ServerReport {
    pub heartbeat_received: u64,
    pub sync_samples: u64,
    pub rejected_sync_outliers: u64,
    pub offset_pc_to_headset_ns: Option<i64>,
    pub latest_tracking_sequence: Option<u32>,
    pub accepted_tracking: u64,
    pub duplicate_tracking: u64,
    pub reordered_tracking: u64,
    pub stream_ready: bool,
    pub synthetic_frames_sent: u64,
    pub video_packets_sent: u64,
    pub intentionally_omitted_video_packets: u64,
    pub latest_reported_post_admission_shortfall: Option<u64>,
    pub keyframe_requests_received: u64,
    pub video_feedback_snapshots_accepted: u64,
    pub latest_video_feedback: Option<VideoFeedback>,
    pub adaptive_pacing: Option<AdaptivePacingReport>,
    pub competing_traffic: Option<CompetingSourceReport>,
    pub udp_socket_queue: SocketQueueReport,
    pub video_phase_elapsed_ns: u64,
    pub udp_metrics: TransportMetrics,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ClientReport {
    pub completed_sync_probes: usize,
    pub rtt: Option<LatencySummary>,
    pub synthetic_frames_completed: u64,
    pub synthetic_frames_missing: u64,
    pub synthetic_bytes_verified: u64,
    pub video_packets_expected: u64,
    pub video_packets_received: u64,
    pub video_packet_shortfall: u64,
    pub video_ended_by_control_stop: bool,
    pub video_feedback_snapshots_sent: u64,
    pub keyframe_requests_sent: u64,
    pub assembly_metrics: AssemblyMetrics,
    pub competing_traffic: Option<CompetingSinkReport>,
    pub udp_socket_queue: SocketQueueReport,
    pub video_phase_elapsed_ns: u64,
    pub udp_metrics: TransportMetrics,
}

impl fmt::Display for ServerReport {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "heartbeat={} sync_samples={} sync_outliers={} frames_sent={} video_admitted={} intentional_omissions={} post_admission_shortfall=",
            self.heartbeat_received,
            self.sync_samples,
            self.rejected_sync_outliers,
            self.synthetic_frames_sent,
            self.video_packets_sent,
            self.intentionally_omitted_video_packets,
        )?;
        match self.latest_reported_post_admission_shortfall {
            Some(shortfall) => write!(formatter, "{shortfall}")?,
            None => write!(formatter, "na")?,
        }
        write!(
            formatter,
            " feedback_accepted={} phase_ns={} adaptive=",
            self.video_feedback_snapshots_accepted, self.video_phase_elapsed_ns,
        )?;
        match self.adaptive_pacing {
            Some(report) => write!(
                formatter,
                "true pacing_initial_us={} pacing_final_us={} windows={} pacing_increases={} pacing_decreases={}",
                report.initial_pacing.as_micros(),
                report.final_pacing.as_micros(),
                report.windows_evaluated,
                report.pacing_increases,
                report.pacing_decreases,
            ),
            None => write!(
                formatter,
                "false pacing_initial_us=na pacing_final_us=na windows=0 pacing_increases=0 pacing_decreases=0"
            ),
        }?;
        write!(formatter, " competing=")?;
        match self.competing_traffic {
            Some(report) => write!(
                formatter,
                "true competing_admitted={} competing_bytes={} competing_would_block={}",
                report.admitted_data_packets, report.admitted_data_bytes, report.would_block,
            ),
            None => write!(
                formatter,
                "false competing_admitted=0 competing_bytes=0 competing_would_block=0"
            ),
        }?;
        write_socket_queue_summary(formatter, "udp", self.udp_socket_queue)
    }
}

impl fmt::Display for ClientReport {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let dropped_frames = self
            .assembly_metrics
            .dropped_incomplete_frames
            .saturating_add(self.assembly_metrics.dropped_expired_frames)
            .saturating_add(self.assembly_metrics.dropped_capacity_frames);
        write!(
            formatter,
            "sync_probes={} rtt_p50_ns=",
            self.completed_sync_probes,
        )?;
        match self.rtt {
            Some(rtt) => write!(formatter, "{} rtt_p95_ns={}", rtt.p50_ns, rtt.p95_ns)?,
            None => write!(formatter, "na rtt_p95_ns=na")?,
        }
        write!(
            formatter,
            " frames_completed={} frames_missing={} bytes_verified={} video_expected={} video_received={} video_shortfall={} video_end={} feedback_sent={} assembler_completed={} assembler_dropped={} assembler_peak_frames={} assembler_peak_bytes={} assembler_retained_bytes={} phase_ns={} competing=",
            self.synthetic_frames_completed,
            self.synthetic_frames_missing,
            self.synthetic_bytes_verified,
            self.video_packets_expected,
            self.video_packets_received,
            self.video_packet_shortfall,
            if self.video_ended_by_control_stop {
                "control_stop"
            } else {
                "datagram_terminal"
            },
            self.video_feedback_snapshots_sent,
            self.assembly_metrics.completed_frames,
            dropped_frames,
            self.assembly_metrics.peak_incomplete_frames,
            self.assembly_metrics.peak_storage_bytes,
            self.assembly_metrics.retained_storage_bytes,
            self.video_phase_elapsed_ns,
        )?;
        match self.competing_traffic {
            Some(report) => write!(
                formatter,
                "true competing_received={} competing_unique={} competing_source_admitted={} competing_shortfall={} competing_invalid={}",
                report.data_packets_received,
                report.unique_data_packets,
                report.source_admitted_packets,
                report.source_to_sink_shortfall,
                report.invalid_datagrams,
            ),
            None => write!(
                formatter,
                "false competing_received=0 competing_unique=0 competing_source_admitted=0 competing_shortfall=0 competing_invalid=0"
            ),
        }?;
        write_socket_queue_summary(formatter, "udp", self.udp_socket_queue)
    }
}

fn write_socket_queue_summary(
    formatter: &mut fmt::Formatter<'_>,
    prefix: &str,
    report: SocketQueueReport,
) -> fmt::Result {
    write!(
        formatter,
        " {prefix}_socket_backend={} {prefix}_socket_samples={} {prefix}_socket_drop_delta=",
        report.backend.as_str(),
        report.samples_observed,
    )?;
    match report.kernel_drop_delta() {
        Some(drops) => write!(formatter, "{drops}"),
        None => write!(formatter, "na"),
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct LatencySummary {
    pub minimum_ns: u64,
    pub p50_ns: u64,
    pub p95_ns: u64,
    pub p99_ns: u64,
    pub maximum_ns: u64,
    pub maximum_adjacent_jitter_ns: u64,
}

pub fn bind_server(address: SocketAddr) -> LabResult<(TcpListener, UdpTransport, SocketAddr)> {
    let listener = TcpListener::bind(address)?;
    let actual = listener.local_addr()?;
    let udp = UdpTransport::bind(actual, DATAGRAM_LIMIT)?;
    Ok((listener, udp, actual))
}

pub fn run_self_test(sync_probes: usize) -> LabResult<()> {
    let address = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0);
    let (listener, udp, actual) = bind_server(address)?;
    let server = thread::spawn(move || run_server(listener, udp, sync_probes));
    let client_report = run_client(actual, sync_probes)?;
    let server_report = server
        .join()
        .map_err(|_| io::Error::other("network-lab server thread panicked"))??;

    if client_report.completed_sync_probes == 0 || server_report.sync_samples == 0 {
        return Err(io::Error::other("localhost clock sync produced no complete samples").into());
    }
    if server_report.heartbeat_received == 0 {
        return Err(io::Error::other("localhost heartbeat was not observed").into());
    }
    if server_report.latest_tracking_sequence != Some(3) {
        return Err(io::Error::other("localhost latest-state tracking did not converge").into());
    }
    if server_report.duplicate_tracking == 0 || server_report.reordered_tracking == 0 {
        return Err(io::Error::other("tracking duplicate/reorder paths were not exercised").into());
    }
    if server_report.udp_metrics.invalid_datagrams < 2 {
        return Err(io::Error::other("invalid/session-stale datagrams were not exercised").into());
    }
    if !server_report.stream_ready
        || server_report.synthetic_frames_sent != 4
        || client_report.synthetic_frames_completed != 3
        || client_report.assembly_metrics.dropped_incomplete_frames != 1
        || client_report.keyframe_requests_sent != 1
        || server_report.keyframe_requests_received != 1
    {
        return Err(io::Error::other("synthetic video loss recovery did not converge").into());
    }

    println!("network-lab localhost self-test passed");
    println!("client_summary {client_report}");
    println!("server_summary {server_report}");
    println!("client report: {client_report:?}");
    println!("server report: {server_report:?}");
    Ok(())
}

pub fn run_soak_self_test(sync_probes: usize, config: SoakConfig) -> LabResult<()> {
    let address = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0);
    let (listener, udp, actual) = bind_server(address)?;
    let server = thread::spawn(move || run_soak_server(listener, udp, sync_probes, config));
    let client_report = run_soak_client(actual, sync_probes, config)?;
    let server_report = server
        .join()
        .map_err(|_| io::Error::other("network-lab soak server thread panicked"))??;

    if server_report.synthetic_frames_sent != u64::from(config.frame_count)
        || client_report.synthetic_frames_completed != u64::from(config.frame_count)
        || client_report.synthetic_frames_missing != 0
        || client_report.video_packet_shortfall != 0
        || client_report.video_feedback_snapshots_sent == 0
        || server_report.video_feedback_snapshots_accepted == 0
        || server_report.latest_video_feedback.is_none_or(|feedback| {
            feedback.expected_packets != client_report.video_packets_expected
                || feedback.packet_shortfall != 0
                || feedback.completed_frames != u64::from(config.frame_count) + 1
        })
        || client_report.synthetic_bytes_verified
            != u64::from(config.frame_count)
                .checked_mul(u64::try_from(config.frame_bytes)?)
                .ok_or_else(|| io::Error::other("soak verified-byte total overflow"))?
        || client_report.assembly_metrics.dropped_incomplete_frames != 0
        || client_report.assembly_metrics.dropped_capacity_frames != 0
        || client_report.assembly_metrics.dropped_expired_frames != 0
        || client_report.assembly_metrics.retained_storage_bytes != 0
    {
        return Err(io::Error::other("localhost sustained-video soak did not converge").into());
    }

    println!("network-lab localhost soak passed");
    println!("client_summary {client_report}");
    println!("server_summary {server_report}");
    println!("client report: {client_report:?}");
    println!("server report: {server_report:?}");
    Ok(())
}

pub fn run_adaptive_self_test(sync_probes: usize, config: SoakConfig) -> LabResult<()> {
    let address = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0);
    let (listener, udp, actual) = bind_server(address)?;
    let server = thread::spawn(move || run_adaptive_server(listener, udp, sync_probes, config));
    let client_report = run_adaptive_client(actual, sync_probes, config)?;
    let server_report = server
        .join()
        .map_err(|_| io::Error::other("network-lab adaptive server thread panicked"))??;

    if server_report.synthetic_frames_sent != u64::from(config.frame_count)
        || client_report.synthetic_frames_completed != u64::from(config.frame_count)
        || client_report.synthetic_frames_missing != 0
        || client_report.video_packet_shortfall != 0
        || server_report.adaptive_pacing.is_none()
        || server_report.latest_video_feedback.is_none()
    {
        return Err(io::Error::other("localhost adaptive-video run did not converge").into());
    }

    println!("network-lab localhost adaptive run passed");
    println!("client_summary {client_report}");
    println!("server_summary {server_report}");
    println!("client report: {client_report:?}");
    println!("server report: {server_report:?}");
    Ok(())
}

pub fn run_impairment_self_test(sync_probes: usize, config: SoakConfig) -> LabResult<()> {
    let (fixed_server, fixed_client) =
        run_local_profile(sync_probes, VideoProfile::ImpairedFixed(config))?;
    let (adaptive_server, adaptive_client) =
        run_local_profile(sync_probes, VideoProfile::ImpairedAdaptive(config))?;
    let adaptive_pacing = adaptive_server
        .adaptive_pacing
        .ok_or_else(|| io::Error::other("impaired adaptive run produced no pacing report"))?;

    if fixed_server.intentionally_omitted_video_packets == 0
        || fixed_client.video_packet_shortfall != fixed_server.intentionally_omitted_video_packets
        || adaptive_server.intentionally_omitted_video_packets == 0
        || adaptive_client.video_packet_shortfall
            != adaptive_server.intentionally_omitted_video_packets
        || adaptive_server.intentionally_omitted_video_packets
            >= fixed_server.intentionally_omitted_video_packets
        || fixed_server.latest_reported_post_admission_shortfall != Some(0)
        || adaptive_server.latest_reported_post_admission_shortfall != Some(0)
        || adaptive_pacing.pacing_increases < 2
        || adaptive_pacing.final_pacing < M4H_RECOVERY_PACING
        || fixed_client.assembly_metrics.retained_storage_bytes != 0
        || adaptive_client.assembly_metrics.retained_storage_bytes != 0
    {
        return Err(io::Error::other("controlled impairment did not converge").into());
    }

    println!("network-lab controlled impairment passed");
    println!("fixed_client_summary {fixed_client}");
    println!("fixed_server_summary {fixed_server}");
    println!("adaptive_client_summary {adaptive_client}");
    println!("adaptive_server_summary {adaptive_server}");
    println!("fixed client report: {fixed_client:?}");
    println!("fixed server report: {fixed_server:?}");
    println!("adaptive client report: {adaptive_client:?}");
    println!("adaptive server report: {adaptive_server:?}");
    Ok(())
}

pub fn run_competing_self_test(
    sync_probes: usize,
    config: SoakConfig,
    traffic: CompetingTrafficConfig,
) -> LabResult<()> {
    let (fixed_server, fixed_client) =
        run_local_competing_profile(sync_probes, config, traffic, false)?;
    let (adaptive_server, adaptive_client) =
        run_local_competing_profile(sync_probes, config, traffic, true)?;
    validate_competing_reports(fixed_server, fixed_client)?;
    validate_competing_reports(adaptive_server, adaptive_client)?;

    println!("network-lab controlled competing traffic passed");
    println!("competition_fixed_client_summary {fixed_client}");
    println!("competition_fixed_server_summary {fixed_server}");
    println!("competition_adaptive_client_summary {adaptive_client}");
    println!("competition_adaptive_server_summary {adaptive_server}");
    if let Some(report) = fixed_server.competing_traffic {
        println!("competition_fixed_source_summary {report}");
    }
    if let Some(report) = fixed_client.competing_traffic {
        println!("competition_fixed_sink_summary {report}");
    }
    if let Some(report) = adaptive_server.competing_traffic {
        println!("competition_adaptive_source_summary {report}");
    }
    if let Some(report) = adaptive_client.competing_traffic {
        println!("competition_adaptive_sink_summary {report}");
    }
    Ok(())
}

fn validate_competing_reports(server: ServerReport, client: ClientReport) -> LabResult<()> {
    let source = server
        .competing_traffic
        .ok_or_else(|| io::Error::other("competing run produced no source report"))?;
    let sink = client
        .competing_traffic
        .ok_or_else(|| io::Error::other("competing run produced no sink report"))?;
    if source.admitted_data_packets == 0
        || sink.data_packets_received == 0
        || sink.source_admitted_packets != source.admitted_data_packets
        || source.start_copies_admitted == 0
        || source.terminal_copies_admitted == 0
        || sink.start_copies_received == 0
        || sink.terminal_copies_received == 0
        || sink.invalid_datagrams != 0
        || client.assembly_metrics.retained_storage_bytes != 0
    {
        return Err(io::Error::other("controlled competing traffic did not converge").into());
    }
    Ok(())
}

fn run_local_competing_profile(
    sync_probes: usize,
    config: SoakConfig,
    traffic: CompetingTrafficConfig,
    adaptive: bool,
) -> LabResult<(ServerReport, ClientReport)> {
    let address = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0);
    let (listener, udp, actual) = bind_server(address)?;
    let sink = bind_sink(actual, 0)?;
    let destination_port = sink.local_addr()?.port();
    let traffic = traffic.with_destination_port(destination_port);
    let profile = if adaptive {
        VideoProfile::CompetingAdaptive(config, traffic)
    } else {
        VideoProfile::CompetingFixed(config, traffic)
    };
    let server =
        thread::spawn(move || run_server_with_profile(listener, udp, sync_probes, profile));
    let client_report = run_client_with_profile_and_sink(actual, sync_probes, profile, Some(sink))?;
    let server_report = server
        .join()
        .map_err(|_| io::Error::other("network-lab competing server thread panicked"))??;
    Ok((server_report, client_report))
}

fn run_local_profile(
    sync_probes: usize,
    profile: VideoProfile,
) -> LabResult<(ServerReport, ClientReport)> {
    let address = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0);
    let (listener, udp, actual) = bind_server(address)?;
    let server =
        thread::spawn(move || run_server_with_profile(listener, udp, sync_probes, profile));
    let client_report = run_client_with_profile(actual, sync_probes, profile)?;
    let server_report = server
        .join()
        .map_err(|_| io::Error::other("network-lab impairment server thread panicked"))??;
    Ok((server_report, client_report))
}

pub fn run_server(
    listener: TcpListener,
    udp: UdpTransport,
    sync_probes: usize,
) -> LabResult<ServerReport> {
    run_server_with_profile(listener, udp, sync_probes, VideoProfile::ScriptedRecovery)
}

pub fn run_soak_server(
    listener: TcpListener,
    udp: UdpTransport,
    sync_probes: usize,
    config: SoakConfig,
) -> LabResult<ServerReport> {
    run_server_with_profile(listener, udp, sync_probes, VideoProfile::Soak(config))
}

pub fn run_adaptive_server(
    listener: TcpListener,
    udp: UdpTransport,
    sync_probes: usize,
    config: SoakConfig,
) -> LabResult<ServerReport> {
    AdaptivePacingController::new(config.packet_pacing)?;
    run_server_with_profile(listener, udp, sync_probes, VideoProfile::Adaptive(config))
}

pub fn run_impaired_fixed_server(
    listener: TcpListener,
    udp: UdpTransport,
    sync_probes: usize,
    config: SoakConfig,
) -> LabResult<ServerReport> {
    run_server_with_profile(
        listener,
        udp,
        sync_probes,
        VideoProfile::ImpairedFixed(config),
    )
}

pub fn run_impaired_adaptive_server(
    listener: TcpListener,
    udp: UdpTransport,
    sync_probes: usize,
    config: SoakConfig,
) -> LabResult<ServerReport> {
    AdaptivePacingController::new(config.packet_pacing)?;
    run_server_with_profile(
        listener,
        udp,
        sync_probes,
        VideoProfile::ImpairedAdaptive(config),
    )
}

pub fn run_competing_fixed_server(
    listener: TcpListener,
    udp: UdpTransport,
    sync_probes: usize,
    config: SoakConfig,
    traffic: CompetingTrafficConfig,
) -> LabResult<ServerReport> {
    run_server_with_profile(
        listener,
        udp,
        sync_probes,
        VideoProfile::CompetingFixed(config, traffic),
    )
}

pub fn run_competing_adaptive_server(
    listener: TcpListener,
    udp: UdpTransport,
    sync_probes: usize,
    config: SoakConfig,
    traffic: CompetingTrafficConfig,
) -> LabResult<ServerReport> {
    AdaptivePacingController::new(config.packet_pacing)?;
    run_server_with_profile(
        listener,
        udp,
        sync_probes,
        VideoProfile::CompetingAdaptive(config, traffic),
    )
}

fn run_server_with_profile(
    listener: TcpListener,
    mut udp: UdpTransport,
    sync_probes: usize,
    profile: VideoProfile,
) -> LabResult<ServerReport> {
    let (stream, peer) = listener.accept()?;
    println!("control connection accepted from {peer}");
    let mut control = TcpControlStream::from_stream(stream, CONTROL_FRAME_LIMIT)?;
    let hello_bytes = receive_control(&mut control, CONTROL_TIMEOUT)?;
    let hello = decode_message(&hello_bytes)?;
    let client_capabilities = match hello.message {
        Message::ClientHello(message) if hello.session_id.get() == 0 => message.capabilities,
        _ => return Err(io::Error::other("expected pre-session ClientHello").into()),
    };
    let server_capabilities = capabilities();
    if client_capabilities
        .codecs
        .intersection(server_capabilities.codecs)
        .is_empty()
    {
        return Err(io::Error::other("client and server share no codec identifier").into());
    }
    send_control(
        &mut control,
        Envelope {
            version: current_version(),
            session_id: SESSION,
            message: Message::ServerHello(ServerHello {
                sequence: Sequence::new(1),
                accepted_version: current_version(),
                session_id: SESSION,
                capabilities: server_capabilities,
            }),
        },
        CONTROL_TIMEOUT,
    )?;

    let minimum_samples = sync_probes.clamp(1, 3);
    let config = ClockSyncConfig::new(
        sync_probes.clamp(1, 32),
        minimum_samples,
        DurationNs::new(5_000_000),
    )?;
    let mut estimator = ClockSyncEstimator::new(ClockDomain::Pc, config);
    let pc_clock = MonotonicClock::new(ClockDomain::Pc);
    let mut receive_buffer = [0_u8; DATAGRAM_LIMIT];
    let mut latest_tracking = LatestValue::new();
    let mut heartbeat_received = 0_u64;
    let mut last_tracking_sequence = None;
    let mut accepted_tracking = 0_u64;
    let mut duplicate_tracking = 0_u64;
    let mut reordered_tracking = 0_u64;
    let mut realtime_peer = None;
    let session_started = Instant::now();
    let mut last_datagram = session_started;
    let mut saw_tracking = false;

    loop {
        if session_started.elapsed() > SERVER_SESSION_TIMEOUT {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "UDP session timed out").into());
        }
        if saw_tracking && last_datagram.elapsed() >= SERVER_IDLE_AFTER_TRACKING {
            break;
        }

        let (bytes, peer, received_at) = match udp.try_receive_from(&mut receive_buffer)? {
            ReceiveOutcome::Received { bytes, peer } => {
                last_datagram = Instant::now();
                (bytes, peer, pc_clock.now()?)
            }
            ReceiveOutcome::WouldBlock => {
                thread::sleep(POLL_PAUSE);
                continue;
            }
        };
        let envelope = match decode_message(&receive_buffer[..bytes]) {
            Ok(envelope) if envelope.session_id == SESSION => envelope,
            Ok(_) | Err(_) => {
                udp.record_invalid();
                continue;
            }
        };
        realtime_peer = Some(peer);

        match envelope.message {
            Message::Heartbeat(_) => {
                heartbeat_received += 1;
                udp.record_received(Channel::Heartbeat, bytes);
            }
            Message::ClockSyncRequest(request) => {
                udp.record_received(Channel::ClockSync, bytes);
                let t3 = pc_clock.now()?;
                let response = Envelope {
                    version: current_version(),
                    session_id: SESSION,
                    message: Message::ClockSyncResponse(ClockSyncResponse {
                        sequence: request.sequence,
                        t1: request.t1,
                        t2: received_at,
                        t3,
                    }),
                };
                send_udp(
                    &mut udp,
                    response,
                    Channel::ClockSync,
                    request.sequence,
                    peer,
                    t3,
                )?;
            }
            Message::ClockSyncComplete(complete) => {
                udp.record_received(Channel::ClockSync, bytes);
                let sample =
                    ClockSyncSample::new(complete.t1, complete.t2, complete.t3, complete.t4)?;
                let _ = estimator.observe(sample, received_at)?;
            }
            Message::Tracking(tracking) => {
                saw_tracking = true;
                udp.record_received(Channel::Tracking, bytes);
                match last_tracking_sequence {
                    None => {
                        latest_tracking.publish(tracking);
                        last_tracking_sequence = Some(tracking.sequence);
                        accepted_tracking += 1;
                    }
                    Some(previous) if tracking.sequence == previous => {
                        duplicate_tracking += 1;
                        udp.record_duplicate(Channel::Tracking);
                    }
                    Some(previous) if tracking.sequence.is_newer_than(previous) => {
                        if latest_tracking.publish(tracking).is_some() {
                            udp.record_replaced(Channel::Tracking);
                        }
                        last_tracking_sequence = Some(tracking.sequence);
                        accepted_tracking += 1;
                    }
                    Some(_) => {
                        reordered_tracking += 1;
                        udp.record_reordered(Channel::Tracking);
                    }
                }
            }
            _ => udp.record_invalid(),
        }
    }

    let tracking = latest_tracking
        .take()
        .ok_or_else(|| io::Error::other("video phase requires one tracking target"))?;
    let realtime_peer =
        realtime_peer.ok_or_else(|| io::Error::other("video phase requires a realtime peer"))?;
    let estimate = estimator
        .estimate()
        .ok_or_else(|| io::Error::other("video phase requires a clock estimate"))?;
    let mapper = ClockMapper::new(SESSION, estimate, profile_mapper_max_age(profile)?)?;
    let video_report = match profile {
        VideoProfile::ScriptedRecovery => run_server_video_phase(
            &mut control,
            &mut udp,
            &pc_clock,
            mapper,
            realtime_peer,
            tracking,
        )?,
        VideoProfile::Soak(_)
        | VideoProfile::Adaptive(_)
        | VideoProfile::ImpairedFixed(_)
        | VideoProfile::ImpairedAdaptive(_)
        | VideoProfile::CompetingFixed(_, _)
        | VideoProfile::CompetingAdaptive(_, _) => run_server_soak_phase(
            &mut control,
            &mut udp,
            &pc_clock,
            mapper,
            realtime_peer,
            tracking,
            profile,
        )?,
        #[cfg(test)]
        VideoProfile::ControlStopFallback(_) => run_server_soak_phase(
            &mut control,
            &mut udp,
            &pc_clock,
            mapper,
            realtime_peer,
            tracking,
            profile,
        )?,
    };

    let disconnect_bytes = receive_control(&mut control, CONTROL_TIMEOUT)?;
    let disconnect = decode_message(&disconnect_bytes)?;
    if !matches!(
        disconnect,
        Envelope {
            session_id: SESSION,
            message: Message::Disconnect(_),
            ..
        }
    ) {
        return Err(io::Error::other("expected session Disconnect").into());
    }

    Ok(ServerReport {
        heartbeat_received,
        sync_samples: estimator.accepted_samples(),
        rejected_sync_outliers: estimator.rejected_outliers(),
        offset_pc_to_headset_ns: Some(estimate.offset_pc_to_headset.as_nanos()),
        latest_tracking_sequence: Some(tracking.sequence.get()),
        accepted_tracking,
        duplicate_tracking,
        reordered_tracking,
        stream_ready: video_report.stream_ready,
        synthetic_frames_sent: video_report.synthetic_frames_sent,
        video_packets_sent: video_report.video_packets_sent,
        intentionally_omitted_video_packets: video_report.intentionally_omitted_video_packets,
        latest_reported_post_admission_shortfall: video_report
            .latest_video_feedback
            .map(|feedback| post_admission_shortfall(video_report.video_packets_sent, feedback)),
        keyframe_requests_received: video_report.keyframe_requests_received,
        video_feedback_snapshots_accepted: video_report.video_feedback_snapshots_accepted,
        latest_video_feedback: video_report.latest_video_feedback,
        adaptive_pacing: video_report.adaptive_pacing,
        competing_traffic: video_report.competing_traffic,
        udp_socket_queue: video_report.udp_socket_queue,
        video_phase_elapsed_ns: video_report.video_phase_elapsed_ns,
        udp_metrics: udp.metrics(),
    })
}

pub fn run_client(server_address: SocketAddr, sync_probes: usize) -> LabResult<ClientReport> {
    run_client_with_profile(server_address, sync_probes, VideoProfile::ScriptedRecovery)
}

pub fn run_soak_client(
    server_address: SocketAddr,
    sync_probes: usize,
    config: SoakConfig,
) -> LabResult<ClientReport> {
    run_client_with_profile(server_address, sync_probes, VideoProfile::Soak(config))
}

pub fn run_adaptive_client(
    server_address: SocketAddr,
    sync_probes: usize,
    config: SoakConfig,
) -> LabResult<ClientReport> {
    AdaptivePacingController::new(config.packet_pacing)?;
    run_client_with_profile(server_address, sync_probes, VideoProfile::Adaptive(config))
}

pub fn run_impaired_fixed_client(
    server_address: SocketAddr,
    sync_probes: usize,
    config: SoakConfig,
) -> LabResult<ClientReport> {
    run_client_with_profile(
        server_address,
        sync_probes,
        VideoProfile::ImpairedFixed(config),
    )
}

pub fn run_impaired_adaptive_client(
    server_address: SocketAddr,
    sync_probes: usize,
    config: SoakConfig,
) -> LabResult<ClientReport> {
    AdaptivePacingController::new(config.packet_pacing)?;
    run_client_with_profile(
        server_address,
        sync_probes,
        VideoProfile::ImpairedAdaptive(config),
    )
}

pub fn run_competing_fixed_client(
    server_address: SocketAddr,
    sync_probes: usize,
    config: SoakConfig,
    traffic: CompetingTrafficConfig,
) -> LabResult<ClientReport> {
    run_client_with_profile(
        server_address,
        sync_probes,
        VideoProfile::CompetingFixed(config, traffic),
    )
}

pub fn run_competing_adaptive_client(
    server_address: SocketAddr,
    sync_probes: usize,
    config: SoakConfig,
    traffic: CompetingTrafficConfig,
) -> LabResult<ClientReport> {
    AdaptivePacingController::new(config.packet_pacing)?;
    run_client_with_profile(
        server_address,
        sync_probes,
        VideoProfile::CompetingAdaptive(config, traffic),
    )
}

fn run_client_with_profile(
    server_address: SocketAddr,
    sync_probes: usize,
    profile: VideoProfile,
) -> LabResult<ClientReport> {
    run_client_with_profile_and_sink(server_address, sync_probes, profile, None)
}

fn run_client_with_profile_and_sink(
    server_address: SocketAddr,
    sync_probes: usize,
    profile: VideoProfile,
    prebound_competing_sink: Option<UdpSocket>,
) -> LabResult<ClientReport> {
    let competing_traffic = profile_competing_traffic(profile);
    let competing_sink = match (competing_traffic, prebound_competing_sink) {
        (Some(config), Some(socket)) => Some(thread::spawn(move || {
            run_competing_sink(socket, server_address.ip(), config)
        })),
        (Some(config), None) => {
            let socket = bind_sink(server_address, config.destination_port)?;
            Some(thread::spawn(move || {
                run_competing_sink(socket, server_address.ip(), config)
            }))
        }
        (None, None) => None,
        (None, Some(_)) => {
            return Err(io::Error::other("prebound competing sink without traffic profile").into())
        }
    };
    let mut control =
        TcpControlStream::connect_timeout(server_address, CONTROL_FRAME_LIMIT, CONTROL_TIMEOUT)?;
    send_control(
        &mut control,
        Envelope {
            version: current_version(),
            session_id: SessionId::new(0),
            message: Message::ClientHello(ClientHello {
                sequence: Sequence::new(0),
                version: current_version(),
                client_name: "network-lab",
                capabilities: capabilities(),
            }),
        },
        CONTROL_TIMEOUT,
    )?;
    let hello_bytes = receive_control(&mut control, CONTROL_TIMEOUT)?;
    let hello = decode_message(&hello_bytes)?;
    if !matches!(hello.message, Message::ServerHello(_)) || hello.session_id != SESSION {
        return Err(io::Error::other("expected matching ServerHello").into());
    }

    let bind_address = match server_address {
        SocketAddr::V4(_) => SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0),
        SocketAddr::V6(_) => SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 0),
    };
    let mut udp = UdpTransport::bind(bind_address, DATAGRAM_LIMIT)?;
    let headset_clock = MonotonicClock::new(ClockDomain::Headset);
    let heartbeat_time = headset_clock.now()?;
    send_udp_bytes(
        &mut udp,
        b"not-a-snailxr-packet",
        Channel::Tracking,
        SessionId::new(2),
        Sequence::new(0),
        server_address,
        heartbeat_time,
    )?;
    send_udp(
        &mut udp,
        Envelope {
            version: current_version(),
            session_id: SessionId::new(2),
            message: Message::Heartbeat(Heartbeat {
                sequence: Sequence::new(0),
                local_time: heartbeat_time,
            }),
        },
        Channel::Heartbeat,
        Sequence::new(0),
        server_address,
        heartbeat_time,
    )?;
    send_udp(
        &mut udp,
        Envelope {
            version: current_version(),
            session_id: SESSION,
            message: Message::Heartbeat(Heartbeat {
                sequence: Sequence::new(0),
                local_time: heartbeat_time,
            }),
        },
        Channel::Heartbeat,
        Sequence::new(0),
        server_address,
        heartbeat_time,
    )?;

    let mut rtt_samples = Vec::with_capacity(sync_probes.min(32));
    let probe_count = sync_probes.min(32);
    for index in 0..probe_count {
        let sequence = Sequence::new(u32::try_from(index).expect("probe count fits in u32"));
        let t1 = headset_clock.now()?;
        send_udp(
            &mut udp,
            Envelope {
                version: current_version(),
                session_id: SESSION,
                message: Message::ClockSyncRequest(ClockSyncRequest { sequence, t1 }),
            },
            Channel::ClockSync,
            sequence,
            server_address,
            t1,
        )?;

        let Some((response, t4)) = receive_clock_response(
            &mut udp,
            &headset_clock,
            sequence,
            &mut [0_u8; DATAGRAM_LIMIT],
        )?
        else {
            continue;
        };
        let sample = ClockSyncSample::new(response.t1, response.t2, response.t3, t4)?;
        rtt_samples.push(sample.observe()?.rtt.as_nanos());
        send_udp(
            &mut udp,
            Envelope {
                version: current_version(),
                session_id: SESSION,
                message: Message::ClockSyncComplete(ClockSyncComplete {
                    sequence,
                    t1: response.t1,
                    t2: response.t2,
                    t3: response.t3,
                    t4,
                }),
            },
            Channel::ClockSync,
            sequence,
            server_address,
            t4,
        )?;
    }

    let target_lead = profile_target_lead(profile)?;
    for sequence_value in [1, 2, 2, 1, 3] {
        let sequence = Sequence::new(sequence_value);
        let pose_time = headset_clock.now()?;
        let target_display_time = pose_time
            .checked_add(target_lead)
            .ok_or_else(|| io::Error::other("tracking target overflow"))?;
        let tracking = TrackingPacket {
            sequence,
            observed_time: pose_time,
            pose_time,
            target_display_time,
            reference_space_generation: Some(1),
            head: TrackedPose {
                pose: Pose::IDENTITY,
                flags: PoseFlags::POSITION_VALID
                    .union(PoseFlags::ORIENTATION_VALID)
                    .union(PoseFlags::TRACKED)
                    .union(PoseFlags::POSITION_TRACKED)
                    .union(PoseFlags::ORIENTATION_TRACKED),
            },
            controllers: [None, None],
        };
        send_udp(
            &mut udp,
            Envelope {
                version: current_version(),
                session_id: SESSION,
                message: Message::Tracking(tracking),
            },
            Channel::Tracking,
            sequence,
            server_address,
            pose_time,
        )?;
    }

    let stream_start_bytes = receive_control(&mut control, CONTROL_TIMEOUT)?;
    let stream_start = decode_message(&stream_start_bytes)?;
    let stream_start = match stream_start {
        Envelope {
            session_id: SESSION,
            message: Message::StreamStart(stream_start),
            ..
        } if stream_start.stream_id == VIDEO_STREAM_ID
            && stream_start.config_revision == VIDEO_CONFIG_REVISION
            && stream_start.configuration == synthetic_stream_configuration()
            && capabilities().supports(stream_start.configuration) =>
        {
            stream_start
        }
        _ => return Err(io::Error::other("expected supported synthetic StreamStart").into()),
    };
    send_control(
        &mut control,
        Envelope {
            version: current_version(),
            session_id: SESSION,
            message: Message::StreamReady(StreamReady {
                sequence: Sequence::new(1),
                stream_id: stream_start.stream_id,
                config_revision: stream_start.config_revision,
            }),
        },
        CONTROL_TIMEOUT,
    )?;

    let video_report = match profile {
        VideoProfile::ScriptedRecovery => run_client_video_phase(
            &mut control,
            &mut udp,
            &headset_clock,
            stream_start.stream_id,
            stream_start.config_revision,
        )?,
        VideoProfile::Soak(config)
        | VideoProfile::Adaptive(config)
        | VideoProfile::ImpairedFixed(config)
        | VideoProfile::ImpairedAdaptive(config)
        | VideoProfile::CompetingFixed(config, _)
        | VideoProfile::CompetingAdaptive(config, _) => run_client_soak_phase(
            &mut control,
            &mut udp,
            &headset_clock,
            server_address,
            stream_start.stream_id,
            stream_start.config_revision,
            config,
            profile,
        )?,
        #[cfg(test)]
        VideoProfile::ControlStopFallback(config) => run_client_soak_phase(
            &mut control,
            &mut udp,
            &headset_clock,
            server_address,
            stream_start.stream_id,
            stream_start.config_revision,
            config,
            profile,
        )?,
    };

    if !video_report.stream_stop_received {
        let stream_stop_bytes =
            receive_control(&mut control, profile_completion_timeout(profile)?)?;
        let stream_stop = decode_message(&stream_stop_bytes)?;
        if !is_expected_stream_stop(stream_stop) {
            return Err(io::Error::other("expected synthetic StreamStop").into());
        }
    }

    send_control(
        &mut control,
        Envelope {
            version: current_version(),
            session_id: SESSION,
            message: Message::Disconnect(Disconnect {
                sequence: Sequence::new(3),
                reason: DisconnectReason::Requested,
            }),
        },
        CONTROL_TIMEOUT,
    )?;

    let competing_traffic = competing_sink
        .map(|sink| {
            sink.join()
                .map_err(|_| io::Error::other("competing traffic sink thread panicked"))?
        })
        .transpose()?;

    Ok(ClientReport {
        completed_sync_probes: rtt_samples.len(),
        rtt: summarize_latencies(&rtt_samples),
        synthetic_frames_completed: video_report.synthetic_frames_completed,
        synthetic_frames_missing: video_report.synthetic_frames_missing,
        synthetic_bytes_verified: video_report.synthetic_bytes_verified,
        video_packets_expected: video_report.video_packets_expected,
        video_packets_received: video_report.video_packets_received,
        video_packet_shortfall: video_report.video_packet_shortfall,
        video_ended_by_control_stop: video_report.stream_stop_received,
        video_feedback_snapshots_sent: video_report.video_feedback_snapshots_sent,
        keyframe_requests_sent: video_report.keyframe_requests_sent,
        assembly_metrics: video_report.assembly_metrics,
        competing_traffic,
        udp_socket_queue: video_report.udp_socket_queue,
        video_phase_elapsed_ns: video_report.video_phase_elapsed_ns,
        udp_metrics: udp.metrics(),
    })
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct VideoServerPhaseReport {
    stream_ready: bool,
    synthetic_frames_sent: u64,
    video_packets_sent: u64,
    intentionally_omitted_video_packets: u64,
    keyframe_requests_received: u64,
    video_feedback_snapshots_accepted: u64,
    latest_video_feedback: Option<VideoFeedback>,
    adaptive_pacing: Option<AdaptivePacingReport>,
    competing_traffic: Option<CompetingSourceReport>,
    udp_socket_queue: SocketQueueReport,
    video_phase_elapsed_ns: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct VideoClientPhaseReport {
    synthetic_frames_completed: u64,
    synthetic_frames_missing: u64,
    synthetic_bytes_verified: u64,
    video_packets_expected: u64,
    video_packets_received: u64,
    video_packet_shortfall: u64,
    stream_stop_received: bool,
    video_feedback_snapshots_sent: u64,
    keyframe_requests_sent: u64,
    assembly_metrics: AssemblyMetrics,
    udp_socket_queue: SocketQueueReport,
    video_phase_elapsed_ns: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum FrameSendPattern {
    Ordered,
    ReorderedWithDuplicate,
    OmitMiddle,
}

fn is_expected_stream_stop(envelope: Envelope<'_>) -> bool {
    matches!(
        envelope,
        Envelope {
            session_id: SESSION,
            message: Message::StreamStop(StreamStop {
                stream_id: VIDEO_STREAM_ID,
                reason: StreamStopReason::Requested,
                ..
            }),
            ..
        }
    )
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct FrameSendReport {
    next_sequence: Sequence,
    packets_sent: u64,
    packets_omitted: u64,
}

fn run_server_video_phase(
    control: &mut TcpControlStream,
    udp: &mut UdpTransport,
    pc_clock: &MonotonicClock,
    mapper: ClockMapper,
    client_address: SocketAddr,
    tracking: TrackingPacket,
) -> LabResult<VideoServerPhaseReport> {
    let socket_queue = SocketQueueSampler::from_local_address(udp.local_address()?);
    let configuration = synthetic_stream_configuration();
    send_control(
        control,
        Envelope {
            version: current_version(),
            session_id: SESSION,
            message: Message::StreamStart(StreamStart {
                sequence: Sequence::new(2),
                stream_id: VIDEO_STREAM_ID,
                config_revision: VIDEO_CONFIG_REVISION,
                initial_frame_id: FrameId::new(1),
                configuration,
                content: snail_protocol::StreamContent::Immersive,
            }),
        },
        CONTROL_TIMEOUT,
    )?;
    let ready_bytes = receive_control(control, CONTROL_TIMEOUT)?;
    let ready = decode_message(&ready_bytes)?;
    if !matches!(
        ready,
        Envelope {
            session_id: SESSION,
            message: Message::StreamReady(StreamReady {
                stream_id: VIDEO_STREAM_ID,
                config_revision: VIDEO_CONFIG_REVISION,
                ..
            }),
            ..
        }
    ) {
        return Err(io::Error::other("expected matching synthetic StreamReady").into());
    }

    let phase_started = Instant::now();
    let mut sequence = Sequence::new(0);
    let mut video_packets_sent = 0_u64;
    let mut intentionally_omitted_video_packets = 0_u64;
    for (frame_id, pattern) in [
        (1, FrameSendPattern::ReorderedWithDuplicate),
        (2, FrameSendPattern::OmitMiddle),
        (3, FrameSendPattern::Ordered),
    ] {
        let report = send_synthetic_frame(
            udp,
            pc_clock,
            mapper,
            client_address,
            tracking,
            FrameId::new(frame_id),
            sequence,
            pattern,
        )?;
        sequence = report.next_sequence;
        video_packets_sent = video_packets_sent.saturating_add(report.packets_sent);
        intentionally_omitted_video_packets =
            intentionally_omitted_video_packets.saturating_add(report.packets_omitted);
    }

    let request_bytes = receive_control(control, CONTROL_TIMEOUT)?;
    let request = decode_message(&request_bytes)?;
    if !matches!(
        request,
        Envelope {
            session_id: SESSION,
            message: Message::KeyframeRequest(KeyframeRequest {
                stream_id: VIDEO_STREAM_ID,
                reason: KeyframeReason::FrameLoss,
                last_good_frame,
                ..
            }),
            ..
        } if last_good_frame == FrameId::new(1)
    ) {
        return Err(io::Error::other("expected coalesced frame-loss keyframe request").into());
    }

    let recovery = send_synthetic_frame(
        udp,
        pc_clock,
        mapper,
        client_address,
        tracking,
        FrameId::new(4),
        sequence,
        FrameSendPattern::Ordered,
    )?;
    video_packets_sent = video_packets_sent.saturating_add(recovery.packets_sent);
    intentionally_omitted_video_packets =
        intentionally_omitted_video_packets.saturating_add(recovery.packets_omitted);

    send_control(
        control,
        Envelope {
            version: current_version(),
            session_id: SESSION,
            message: Message::StreamStop(StreamStop {
                sequence: Sequence::new(3),
                stream_id: VIDEO_STREAM_ID,
                reason: StreamStopReason::Requested,
            }),
        },
        CONTROL_TIMEOUT,
    )?;

    Ok(VideoServerPhaseReport {
        stream_ready: true,
        synthetic_frames_sent: 4,
        video_packets_sent,
        intentionally_omitted_video_packets,
        keyframe_requests_received: 1,
        video_feedback_snapshots_accepted: 0,
        latest_video_feedback: None,
        adaptive_pacing: None,
        competing_traffic: None,
        udp_socket_queue: socket_queue.finish(),
        video_phase_elapsed_ns: elapsed_ns(phase_started),
    })
}

fn run_server_soak_phase(
    control: &mut TcpControlStream,
    udp: &mut UdpTransport,
    pc_clock: &MonotonicClock,
    mapper: ClockMapper,
    client_address: SocketAddr,
    tracking: TrackingPacket,
    profile: VideoProfile,
) -> LabResult<VideoServerPhaseReport> {
    let mut socket_queue = SocketQueueSampler::from_local_address(udp.local_address()?);
    let (config, adaptive, impairment) = match profile {
        VideoProfile::Soak(config) => (config, false, PacketImpairment::None),
        VideoProfile::Adaptive(config) => (config, true, PacketImpairment::None),
        VideoProfile::ImpairedFixed(config) => (config, false, PacketImpairment::M4hRateGate),
        VideoProfile::ImpairedAdaptive(config) => (config, true, PacketImpairment::M4hRateGate),
        VideoProfile::CompetingFixed(config, _) => (config, false, PacketImpairment::None),
        VideoProfile::CompetingAdaptive(config, _) => (config, true, PacketImpairment::None),
        #[cfg(test)]
        VideoProfile::ControlStopFallback(config) => {
            (config, false, PacketImpairment::TerminalOnly)
        }
        VideoProfile::ScriptedRecovery => {
            return Err(io::Error::other("invalid sustained-video profile").into())
        }
    };
    send_control(
        control,
        Envelope {
            version: current_version(),
            session_id: SESSION,
            message: Message::StreamStart(StreamStart {
                sequence: Sequence::new(2),
                stream_id: VIDEO_STREAM_ID,
                config_revision: VIDEO_CONFIG_REVISION,
                initial_frame_id: FrameId::new(1),
                configuration: synthetic_stream_configuration(),
                content: snail_protocol::StreamContent::Immersive,
            }),
        },
        CONTROL_TIMEOUT,
    )?;
    let ready_bytes = receive_control(control, CONTROL_TIMEOUT)?;
    let ready = decode_message(&ready_bytes)?;
    if !matches!(
        ready,
        Envelope {
            session_id: SESSION,
            message: Message::StreamReady(StreamReady {
                stream_id: VIDEO_STREAM_ID,
                config_revision: VIDEO_CONFIG_REVISION,
                ..
            }),
            ..
        }
    ) {
        return Err(io::Error::other("expected matching sustained-video StreamReady").into());
    }

    let competing_source = profile_competing_traffic(profile).map(|traffic| {
        let target = SocketAddr::new(client_address.ip(), traffic.destination_port);
        thread::spawn(move || run_competing_source(target, traffic))
    });

    let phase_started = Instant::now();
    let mut sequence = Sequence::new(0);
    let mut video_packets_sent = 0_u64;
    let mut intentionally_omitted_video_packets = 0_u64;
    let mut feedback_buffer = [0_u8; DATAGRAM_LIMIT];
    let mut latest_video_feedback = None;
    let mut video_feedback_snapshots_accepted = 0_u64;
    let mut adaptive_controller = adaptive
        .then(|| AdaptivePacingController::new(config.packet_pacing))
        .transpose()?;
    let mut last_adaptive_feedback_sequence = None;
    let mut next_socket_sample = 4_096_u64;
    for frame_number in 1..=config.frame_count {
        let frame_id = FrameId::new(u64::from(frame_number));
        let flags = if frame_number == 1 {
            FrameFlags::KEYFRAME.union(FrameFlags::REFERENCE_FRAME)
        } else {
            FrameFlags::DISCARDABLE
        };
        let packet_pacing = adaptive_controller.as_ref().map_or(
            config.packet_pacing,
            AdaptivePacingController::current_pacing,
        );
        let report = send_synthetic_frame_with_options(
            udp,
            pc_clock,
            mapper,
            client_address,
            tracking,
            frame_id,
            config.frame_bytes,
            flags,
            sequence,
            FrameSendPattern::Ordered,
            packet_pacing,
            impairment,
        )?;
        sequence = report.next_sequence;
        video_packets_sent = video_packets_sent.saturating_add(report.packets_sent);
        intentionally_omitted_video_packets =
            intentionally_omitted_video_packets.saturating_add(report.packets_omitted);
        if video_packets_sent >= next_socket_sample {
            socket_queue.sample();
            while video_packets_sent >= next_socket_sample {
                next_socket_sample = next_socket_sample.saturating_add(4_096);
            }
        }
        video_feedback_snapshots_accepted =
            video_feedback_snapshots_accepted.saturating_add(drain_video_feedback(
                udp,
                client_address,
                &mut feedback_buffer,
                &mut latest_video_feedback,
            )?);
        observe_adaptive_feedback(
            adaptive_controller.as_mut(),
            latest_video_feedback,
            &mut last_adaptive_feedback_sequence,
        )?;
    }

    let terminal_frame_id = FrameId::new(u64::from(config.frame_count) + 1);
    let terminal = send_synthetic_frame_with_options(
        udp,
        pc_clock,
        mapper,
        client_address,
        tracking,
        terminal_frame_id,
        1,
        FrameFlags::KEYFRAME.union(FrameFlags::END_OF_STREAM),
        sequence,
        FrameSendPattern::Ordered,
        adaptive_controller.as_ref().map_or(
            config.packet_pacing,
            AdaptivePacingController::current_pacing,
        ),
        impairment,
    )?;
    video_packets_sent = video_packets_sent.saturating_add(terminal.packets_sent);
    intentionally_omitted_video_packets =
        intentionally_omitted_video_packets.saturating_add(terminal.packets_omitted);
    video_feedback_snapshots_accepted =
        video_feedback_snapshots_accepted.saturating_add(await_final_video_feedback(
            udp,
            client_address,
            &mut feedback_buffer,
            &mut latest_video_feedback,
            soak_expected_packets(config)?,
        )?);
    observe_adaptive_feedback(
        adaptive_controller.as_mut(),
        latest_video_feedback,
        &mut last_adaptive_feedback_sequence,
    )?;

    let competing_traffic = competing_source
        .map(|source| {
            source
                .join()
                .map_err(|_| io::Error::other("competing traffic source thread panicked"))?
        })
        .transpose()?;

    send_control(
        control,
        Envelope {
            version: current_version(),
            session_id: SESSION,
            message: Message::StreamStop(StreamStop {
                sequence: Sequence::new(3),
                stream_id: VIDEO_STREAM_ID,
                reason: StreamStopReason::Requested,
            }),
        },
        CONTROL_TIMEOUT,
    )?;

    let expected_packets = soak_expected_packets(config)?;
    if latest_video_feedback.is_none_or(|feedback| feedback.expected_packets < expected_packets) {
        video_feedback_snapshots_accepted =
            video_feedback_snapshots_accepted.saturating_add(await_final_video_feedback(
                udp,
                client_address,
                &mut feedback_buffer,
                &mut latest_video_feedback,
                expected_packets,
            )?);
        observe_adaptive_feedback(
            adaptive_controller.as_mut(),
            latest_video_feedback,
            &mut last_adaptive_feedback_sequence,
        )?;
    }

    Ok(VideoServerPhaseReport {
        stream_ready: true,
        synthetic_frames_sent: u64::from(config.frame_count),
        video_packets_sent,
        intentionally_omitted_video_packets,
        keyframe_requests_received: 0,
        video_feedback_snapshots_accepted,
        latest_video_feedback,
        adaptive_pacing: adaptive_controller.map(|controller| controller.report()),
        competing_traffic,
        udp_socket_queue: socket_queue.finish(),
        video_phase_elapsed_ns: elapsed_ns(phase_started),
    })
}

fn run_client_video_phase(
    control: &mut TcpControlStream,
    udp: &mut UdpTransport,
    headset_clock: &MonotonicClock,
    stream_id: StreamId,
    config_revision: u32,
) -> LabResult<VideoClientPhaseReport> {
    let socket_queue = SocketQueueSampler::from_local_address(udp.local_address()?);
    let mut assembler =
        BoundedFrameAssembler::new(AssemblerConfig::m4(stream_id, config_revision)?)?;
    let mut receive_buffer = [0_u8; DATAGRAM_LIMIT];
    let mut last_video_sequence = None;
    let mut synthetic_frames_completed = 0_u64;
    let mut synthetic_bytes_verified = 0_u64;
    let mut video_packets_received = 0_u64;
    let mut keyframe_requests_sent = 0_u64;
    let started = Instant::now();

    while synthetic_frames_completed < 3 {
        if started.elapsed() >= VIDEO_TIMEOUT {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "synthetic video receive timed out",
            )
            .into());
        }
        let bytes = match udp.try_receive_from(&mut receive_buffer)? {
            ReceiveOutcome::Received { bytes, .. } => bytes,
            ReceiveOutcome::WouldBlock => {
                thread::sleep(POLL_PAUSE);
                continue;
            }
        };
        let envelope = match decode_message(&receive_buffer[..bytes]) {
            Ok(envelope) if envelope.session_id == SESSION => envelope,
            Ok(_) | Err(_) => {
                udp.record_invalid();
                continue;
            }
        };
        let packet = match envelope.message {
            Message::Video(packet) => packet,
            _ => {
                udp.record_invalid();
                continue;
            }
        };
        udp.record_received(Channel::Video, bytes);
        video_packets_received = video_packets_received.saturating_add(1);
        match last_video_sequence {
            None => last_video_sequence = Some(packet.sequence),
            Some(previous) if packet.sequence == previous => {}
            Some(previous) if packet.sequence.is_newer_than(previous) => {
                last_video_sequence = Some(packet.sequence);
            }
            Some(_) => udp.record_reordered(Channel::Video),
        }

        let now = headset_clock.now()?;
        let update = assembler.push(packet, now)?;
        if update.disposition == FragmentDisposition::Duplicate {
            udp.record_duplicate(Channel::Video);
        }
        if update.incomplete_frames_dropped != 0 && keyframe_requests_sent == 0 {
            send_control(
                control,
                Envelope {
                    version: current_version(),
                    session_id: SESSION,
                    message: Message::KeyframeRequest(KeyframeRequest {
                        sequence: Sequence::new(2),
                        stream_id,
                        reason: KeyframeReason::FrameLoss,
                        last_good_frame: FrameId::new(1),
                    }),
                },
                CONTROL_TIMEOUT,
            )?;
            keyframe_requests_sent = 1;
        }
        if let Some(frame) = update.completed {
            if !verify_synthetic_frame(frame.metadata.frame_id, &frame.bytes) {
                return Err(io::Error::other("synthetic frame verification failed").into());
            }
            synthetic_frames_completed = synthetic_frames_completed.saturating_add(1);
            synthetic_bytes_verified = synthetic_bytes_verified
                .saturating_add(u64::try_from(frame.bytes.len()).unwrap_or(u64::MAX));
        }
    }

    let assembly_metrics = assembler.metrics();
    if assembly_metrics.dropped_incomplete_frames != 1
        || assembly_metrics.completed_frames != 3
        || keyframe_requests_sent != 1
        || assembly_metrics.retained_storage_bytes != 0
    {
        return Err(io::Error::other("bounded video recovery invariants failed").into());
    }
    Ok(VideoClientPhaseReport {
        synthetic_frames_completed,
        synthetic_frames_missing: 1,
        synthetic_bytes_verified,
        video_packets_expected: 20,
        video_packets_received,
        video_packet_shortfall: 20_u64.saturating_sub(video_packets_received),
        stream_stop_received: false,
        video_feedback_snapshots_sent: 0,
        keyframe_requests_sent,
        assembly_metrics,
        udp_socket_queue: socket_queue.finish(),
        video_phase_elapsed_ns: elapsed_ns(started),
    })
}

#[allow(clippy::too_many_arguments)]
fn run_client_soak_phase(
    control: &mut TcpControlStream,
    udp: &mut UdpTransport,
    headset_clock: &MonotonicClock,
    server_address: SocketAddr,
    stream_id: StreamId,
    config_revision: u32,
    config: SoakConfig,
    profile: VideoProfile,
) -> LabResult<VideoClientPhaseReport> {
    let mut socket_queue = SocketQueueSampler::from_local_address(udp.local_address()?);
    let mut assembler =
        BoundedFrameAssembler::new(AssemblerConfig::m4(stream_id, config_revision)?)?;
    let mut receive_buffer = [0_u8; DATAGRAM_LIMIT];
    let mut last_video_sequence = None;
    let mut synthetic_frames_completed = 0_u64;
    let mut synthetic_bytes_verified = 0_u64;
    let mut video_packets_received = 0_u64;
    let mut video_duplicate_packets = 0_u32;
    let mut video_reordered_packets = 0_u32;
    let mut maximum_sequence_gap = 0_u32;
    let mut feedback_sequence = Sequence::new(0);
    let mut video_feedback_snapshots_sent = 0_u64;
    let terminal_frame_id = FrameId::new(u64::from(config.frame_count) + 1);
    let timeout = profile_video_timeout(profile)?;
    let started = Instant::now();
    let mut next_socket_sample = 4_096_u64;
    let mut stream_stop_received = false;

    loop {
        match control.try_receive()? {
            ControlReceiveOutcome::Frame(frame) => {
                if !is_expected_stream_stop(decode_message(frame)?) {
                    return Err(io::Error::other(
                        "unexpected control message during sustained video",
                    )
                    .into());
                }
                assembler.finish_stream();
                for _ in 0..FINAL_FEEDBACK_COPIES {
                    send_video_feedback(
                        udp,
                        headset_clock,
                        server_address,
                        stream_id,
                        feedback_sequence,
                        last_video_sequence,
                        video_packets_received,
                        video_duplicate_packets,
                        video_reordered_packets,
                        maximum_sequence_gap,
                        assembler.metrics(),
                    )?;
                    feedback_sequence = feedback_sequence.next();
                    video_feedback_snapshots_sent = video_feedback_snapshots_sent.saturating_add(1);
                }
                stream_stop_received = true;
                break;
            }
            ControlReceiveOutcome::WouldBlock => {}
        }
        if started.elapsed() >= timeout {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "sustained synthetic video receive timed out",
            )
            .into());
        }
        let bytes = match udp.try_receive_from(&mut receive_buffer)? {
            ReceiveOutcome::Received { bytes, .. } => bytes,
            ReceiveOutcome::WouldBlock => {
                thread::sleep(POLL_PAUSE);
                continue;
            }
        };
        let envelope = match decode_message(&receive_buffer[..bytes]) {
            Ok(envelope) if envelope.session_id == SESSION => envelope,
            Ok(_) | Err(_) => {
                udp.record_invalid();
                continue;
            }
        };
        let packet = match envelope.message {
            Message::Video(packet) => packet,
            _ => {
                udp.record_invalid();
                continue;
            }
        };
        udp.record_received(Channel::Video, bytes);
        video_packets_received = video_packets_received.saturating_add(1);
        if video_packets_received >= next_socket_sample {
            socket_queue.sample();
            while video_packets_received >= next_socket_sample {
                next_socket_sample = next_socket_sample.saturating_add(4_096);
            }
        }
        match last_video_sequence {
            None => {
                maximum_sequence_gap = maximum_sequence_gap.max(packet.sequence.get());
                last_video_sequence = Some(packet.sequence);
            }
            Some(previous) if packet.sequence == previous => {}
            Some(previous) if packet.sequence.is_newer_than(previous) => {
                maximum_sequence_gap = maximum_sequence_gap.max(
                    packet
                        .sequence
                        .get()
                        .wrapping_sub(previous.get())
                        .saturating_sub(1),
                );
                last_video_sequence = Some(packet.sequence);
            }
            Some(_) => {
                video_reordered_packets = video_reordered_packets.saturating_add(1);
                udp.record_reordered(Channel::Video);
            }
        }

        let update = assembler.push(packet, headset_clock.now()?)?;
        if update.disposition == FragmentDisposition::Duplicate {
            video_duplicate_packets = video_duplicate_packets.saturating_add(1);
            udp.record_duplicate(Channel::Video);
        }
        let mut terminal_received = false;
        if let Some(frame) = update.completed {
            if frame.metadata.flags.contains(FrameFlags::END_OF_STREAM) {
                if frame.metadata.frame_id != terminal_frame_id
                    || !verify_synthetic_frame_with_length(terminal_frame_id, &frame.bytes, 1)
                {
                    return Err(io::Error::other("invalid sustained-video terminal frame").into());
                }
                terminal_received = true;
            } else if frame.metadata.frame_id >= terminal_frame_id
                || !verify_synthetic_frame_with_length(
                    frame.metadata.frame_id,
                    &frame.bytes,
                    config.frame_bytes,
                )
            {
                return Err(
                    io::Error::other("sustained synthetic frame verification failed").into(),
                );
            } else {
                synthetic_frames_completed = synthetic_frames_completed.saturating_add(1);
                synthetic_bytes_verified = synthetic_bytes_verified
                    .saturating_add(u64::try_from(frame.bytes.len()).unwrap_or(u64::MAX));
            }
        }

        let feedback_copies = if terminal_received {
            FINAL_FEEDBACK_COPIES
        } else if video_packets_received.is_multiple_of(VIDEO_FEEDBACK_PACKET_INTERVAL) {
            1
        } else {
            0
        };
        for _ in 0..feedback_copies {
            send_video_feedback(
                udp,
                headset_clock,
                server_address,
                stream_id,
                feedback_sequence,
                last_video_sequence,
                video_packets_received,
                video_duplicate_packets,
                video_reordered_packets,
                maximum_sequence_gap,
                assembler.metrics(),
            )?;
            feedback_sequence = feedback_sequence.next();
            video_feedback_snapshots_sent = video_feedback_snapshots_sent.saturating_add(1);
        }
        if terminal_received {
            break;
        }
    }

    let assembly_metrics = assembler.metrics();
    let video_packets_expected = soak_expected_packets(config)?;
    let unique_video_packets =
        video_packets_received.saturating_sub(assembly_metrics.duplicate_fragments);
    if synthetic_frames_completed > u64::from(config.frame_count)
        || assembly_metrics.retained_storage_bytes != 0
    {
        return Err(io::Error::other("bounded sustained-video invariants failed").into());
    }
    Ok(VideoClientPhaseReport {
        synthetic_frames_completed,
        synthetic_frames_missing: u64::from(config.frame_count) - synthetic_frames_completed,
        synthetic_bytes_verified,
        video_packets_expected,
        video_packets_received,
        video_packet_shortfall: video_packets_expected.saturating_sub(unique_video_packets),
        stream_stop_received,
        video_feedback_snapshots_sent,
        keyframe_requests_sent: 0,
        assembly_metrics,
        udp_socket_queue: socket_queue.finish(),
        video_phase_elapsed_ns: elapsed_ns(started),
    })
}

#[allow(clippy::too_many_arguments)]
fn send_video_feedback(
    udp: &mut UdpTransport,
    headset_clock: &MonotonicClock,
    server_address: SocketAddr,
    stream_id: StreamId,
    feedback_sequence: Sequence,
    highest_video_sequence: Option<Sequence>,
    video_packets_received: u64,
    duplicate_packets: u32,
    reordered_packets: u32,
    maximum_sequence_gap: u32,
    assembly_metrics: AssemblyMetrics,
) -> LabResult<()> {
    let observed_time = headset_clock.now()?;
    let expected_packets = highest_video_sequence
        .map(|sequence| u64::from(sequence.get()) + 1)
        .unwrap_or(0);
    let unique_packets = video_packets_received.saturating_sub(u64::from(duplicate_packets));
    let dropped_frames = assembly_metrics
        .dropped_incomplete_frames
        .saturating_add(assembly_metrics.dropped_expired_frames)
        .saturating_add(assembly_metrics.dropped_capacity_frames);
    send_udp(
        udp,
        Envelope {
            version: current_version(),
            session_id: SESSION,
            message: Message::VideoFeedback(VideoFeedback {
                sequence: feedback_sequence,
                stream_id,
                observed_time,
                expected_packets,
                received_packets: video_packets_received,
                packet_shortfall: expected_packets.saturating_sub(unique_packets),
                duplicate_packets,
                reordered_packets,
                completed_frames: assembly_metrics.completed_frames,
                dropped_frames,
                maximum_sequence_gap,
            }),
        },
        Channel::Telemetry,
        feedback_sequence,
        server_address,
        observed_time,
    )
}

fn await_final_video_feedback(
    udp: &mut UdpTransport,
    client_address: SocketAddr,
    receive_buffer: &mut [u8; DATAGRAM_LIMIT],
    latest: &mut Option<VideoFeedback>,
    expected_packets: u64,
) -> LabResult<u64> {
    let started = Instant::now();
    let mut accepted = 0_u64;
    loop {
        accepted = accepted.saturating_add(drain_video_feedback(
            udp,
            client_address,
            receive_buffer,
            latest,
        )?);
        if latest.is_some_and(|feedback| feedback.expected_packets >= expected_packets)
            || started.elapsed() >= FINAL_FEEDBACK_TIMEOUT
        {
            return Ok(accepted);
        }
        thread::sleep(POLL_PAUSE);
    }
}

fn drain_video_feedback(
    udp: &mut UdpTransport,
    client_address: SocketAddr,
    receive_buffer: &mut [u8; DATAGRAM_LIMIT],
    latest: &mut Option<VideoFeedback>,
) -> LabResult<u64> {
    let mut accepted = 0_u64;
    loop {
        let (bytes, peer) = match udp.try_receive_from(receive_buffer)? {
            ReceiveOutcome::Received { bytes, peer } => (bytes, peer),
            ReceiveOutcome::WouldBlock => return Ok(accepted),
        };
        let feedback = match decode_message(&receive_buffer[..bytes]) {
            Ok(Envelope {
                session_id: SESSION,
                message: Message::VideoFeedback(feedback),
                ..
            }) if peer == client_address && feedback.stream_id == VIDEO_STREAM_ID => feedback,
            Ok(_) | Err(_) => {
                udp.record_invalid();
                continue;
            }
        };
        udp.record_received(Channel::Telemetry, bytes);
        match *latest {
            None => {
                *latest = Some(feedback);
                accepted = accepted.saturating_add(1);
            }
            Some(previous) if feedback.sequence == previous.sequence => {
                udp.record_duplicate(Channel::Telemetry);
            }
            Some(previous) if feedback.sequence.is_newer_than(previous.sequence) => {
                if !feedback_counters_are_monotonic(previous, feedback) {
                    udp.record_invalid();
                    continue;
                }
                *latest = Some(feedback);
                accepted = accepted.saturating_add(1);
                udp.record_replaced(Channel::Telemetry);
            }
            Some(_) => udp.record_reordered(Channel::Telemetry),
        }
    }
}

fn feedback_counters_are_monotonic(previous: VideoFeedback, current: VideoFeedback) -> bool {
    current.observed_time >= previous.observed_time
        && current.expected_packets >= previous.expected_packets
        && current.received_packets >= previous.received_packets
        && current.duplicate_packets >= previous.duplicate_packets
        && current.reordered_packets >= previous.reordered_packets
        && current.completed_frames >= previous.completed_frames
        && current.dropped_frames >= previous.dropped_frames
        && current.maximum_sequence_gap >= previous.maximum_sequence_gap
}

fn post_admission_shortfall(admitted_packets: u64, feedback: VideoFeedback) -> u64 {
    let uniquely_received = feedback
        .received_packets
        .saturating_sub(u64::from(feedback.duplicate_packets));
    admitted_packets.saturating_sub(uniquely_received)
}

fn observe_adaptive_feedback(
    controller: Option<&mut AdaptivePacingController>,
    latest: Option<VideoFeedback>,
    last_sequence: &mut Option<Sequence>,
) -> LabResult<()> {
    let (Some(controller), Some(feedback)) = (controller, latest) else {
        return Ok(());
    };
    if *last_sequence != Some(feedback.sequence) {
        if let Some(event) = controller.observe(feedback)? {
            println!("adaptive_window {event}");
        }
        *last_sequence = Some(feedback.sequence);
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn send_synthetic_frame(
    udp: &mut UdpTransport,
    pc_clock: &MonotonicClock,
    mapper: ClockMapper,
    target: SocketAddr,
    tracking: TrackingPacket,
    frame_id: FrameId,
    first_sequence: Sequence,
    pattern: FrameSendPattern,
) -> LabResult<FrameSendReport> {
    let flags = match frame_id.get() {
        1 | 4 => FrameFlags::KEYFRAME.union(FrameFlags::REFERENCE_FRAME),
        2 => FrameFlags::REFERENCE_FRAME,
        _ => FrameFlags::DISCARDABLE,
    };
    send_synthetic_frame_with_options(
        udp,
        pc_clock,
        mapper,
        target,
        tracking,
        frame_id,
        synthetic_frame_length(frame_id),
        flags,
        first_sequence,
        pattern,
        VIDEO_PACKET_PACING,
        PacketImpairment::None,
    )
}

#[allow(clippy::too_many_arguments)]
fn send_synthetic_frame_with_options(
    udp: &mut UdpTransport,
    pc_clock: &MonotonicClock,
    mapper: ClockMapper,
    target: SocketAddr,
    tracking: TrackingPacket,
    frame_id: FrameId,
    frame_bytes: usize,
    flags: FrameFlags,
    first_sequence: Sequence,
    pattern: FrameSendPattern,
    packet_pacing: Duration,
    impairment: PacketImpairment,
) -> LabResult<FrameSendReport> {
    let frame = make_synthetic_frame_with_length(frame_id, frame_bytes);
    let frame_offset = frame_id
        .get()
        .checked_sub(1)
        .and_then(|value| VIDEO_FRAME_INTERVAL.as_nanos().checked_mul(value))
        .ok_or_else(|| io::Error::other("synthetic frame target overflow"))?;
    let target_display_time = tracking
        .target_display_time
        .checked_add(DurationNs::new(frame_offset))
        .ok_or_else(|| io::Error::other("synthetic frame target overflow"))?;
    let packetizer = VideoPacketizer::new(
        &frame,
        VIDEO_STREAM_ID,
        FrameMetadata {
            frame_id,
            config_revision: VIDEO_CONFIG_REVISION,
            source_time: pc_clock.now()?,
            target_display_time,
            render_pose_time: tracking.pose_time,
            render_pose: tracking.head.pose,
            reference_space_generation: 1,
            flags,
        },
        first_sequence,
        DATAGRAM_LIMIT,
    )?;

    let mut packets_sent = 0_u64;
    let mut packets_omitted = 0_u64;
    let mut send_index = |index, force_omit| -> LabResult<()> {
        let packet = packetizer.packet(index)?;
        if force_omit
            || impairment.omits(
                packet.sequence,
                packet_pacing,
                packet.metadata.flags.contains(FrameFlags::END_OF_STREAM),
            )
        {
            packets_omitted = packets_omitted.saturating_add(1);
            return Ok(());
        }
        send_video_packet(udp, pc_clock, mapper, target, packet, packet_pacing)?;
        packets_sent = packets_sent.saturating_add(1);
        Ok(())
    };
    match pattern {
        FrameSendPattern::Ordered => {
            for index in 0..packetizer.packet_count() {
                send_index(index, false)?;
            }
        }
        FrameSendPattern::ReorderedWithDuplicate => {
            let last = packetizer.packet_count() - 1;
            send_index(last, false)?;
            for index in 0..last {
                send_index(index, false)?;
                if index == 0 {
                    send_index(index, false)?;
                }
            }
        }
        FrameSendPattern::OmitMiddle => {
            let omitted = packetizer.packet_count() / 2;
            for index in 0..packetizer.packet_count() {
                send_index(index, index == omitted)?;
            }
        }
    }
    Ok(FrameSendReport {
        next_sequence: Sequence::new(
            first_sequence
                .get()
                .wrapping_add(u32::from(packetizer.packet_count())),
        ),
        packets_sent,
        packets_omitted,
    })
}

fn send_video_packet(
    udp: &mut UdpTransport,
    pc_clock: &MonotonicClock,
    mapper: ClockMapper,
    target: SocketAddr,
    packet: VideoPacket<'_>,
    packet_pacing: Duration,
) -> LabResult<()> {
    let now = pc_clock.now()?;
    let deadline = mapper.headset_to_pc(SESSION, packet.metadata.target_display_time, now)?;
    let mut bytes = [0_u8; DATAGRAM_LIMIT];
    let written = encode_message(
        &Envelope {
            version: current_version(),
            session_id: SESSION,
            message: Message::Video(packet),
        },
        &mut bytes,
    )?;
    send_udp_bytes_with_metadata(
        udp,
        &bytes[..written],
        Channel::Video,
        SESSION,
        packet.sequence,
        Some(packet.metadata.frame_id),
        Some(deadline),
        target,
        now,
    )?;
    thread::sleep(packet_pacing);
    Ok(())
}

fn synthetic_stream_configuration() -> StreamProtocolConfiguration {
    StreamProtocolConfiguration {
        stream: StreamConfiguration::new(64, 64, 90_000, 1_000_000)
            .expect("synthetic stream constants are nonzero"),
        codec: CodecId::SYNTHETIC_LAB,
        view_layout: ViewLayout::Mono,
    }
}

fn profile_target_lead(profile: VideoProfile) -> LabResult<DurationNs> {
    match profile {
        VideoProfile::ScriptedRecovery => Ok(VIDEO_TARGET_LEAD),
        VideoProfile::Soak(config)
        | VideoProfile::ImpairedFixed(config)
        | VideoProfile::CompetingFixed(config, _) => duration_ns(
            soak_nominal_duration(config)?
                .checked_add(Duration::from_secs(5))
                .ok_or_else(|| io::Error::other("soak target-lead overflow"))?,
        ),
        #[cfg(test)]
        VideoProfile::ControlStopFallback(config) => duration_ns(
            soak_nominal_duration(config)?
                .checked_add(Duration::from_secs(5))
                .ok_or_else(|| io::Error::other("soak target-lead overflow"))?,
        ),
        VideoProfile::Adaptive(config)
        | VideoProfile::ImpairedAdaptive(config)
        | VideoProfile::CompetingAdaptive(config, _) => duration_ns(
            soak_duration_at_pacing(config, MAX_ADAPTIVE_PACING)?
                .checked_add(Duration::from_secs(5))
                .ok_or_else(|| io::Error::other("adaptive target-lead overflow"))?,
        ),
    }
}

fn profile_video_timeout(profile: VideoProfile) -> LabResult<Duration> {
    match profile {
        VideoProfile::ScriptedRecovery => Ok(VIDEO_TIMEOUT),
        VideoProfile::Soak(config)
        | VideoProfile::ImpairedFixed(config)
        | VideoProfile::CompetingFixed(config, _) => soak_nominal_duration(config)?
            .checked_add(Duration::from_secs(10))
            .ok_or_else(|| io::Error::other("soak receive-timeout overflow").into()),
        #[cfg(test)]
        VideoProfile::ControlStopFallback(config) => soak_nominal_duration(config)?
            .checked_add(Duration::from_secs(10))
            .ok_or_else(|| io::Error::other("soak receive-timeout overflow").into()),
        VideoProfile::Adaptive(config)
        | VideoProfile::ImpairedAdaptive(config)
        | VideoProfile::CompetingAdaptive(config, _) => {
            soak_duration_at_pacing(config, MAX_ADAPTIVE_PACING)?
                .checked_add(Duration::from_secs(10))
                .ok_or_else(|| io::Error::other("adaptive receive-timeout overflow").into())
        }
    }
}

fn profile_mapper_max_age(profile: VideoProfile) -> LabResult<DurationNs> {
    match profile {
        VideoProfile::ScriptedRecovery => Ok(DurationNs::new(5_000_000_000)),
        VideoProfile::Soak(config)
        | VideoProfile::ImpairedFixed(config)
        | VideoProfile::CompetingFixed(config, _) => duration_ns(
            soak_nominal_duration(config)?
                .checked_add(Duration::from_secs(15))
                .ok_or_else(|| io::Error::other("soak mapper-age overflow"))?,
        ),
        #[cfg(test)]
        VideoProfile::ControlStopFallback(config) => duration_ns(
            soak_nominal_duration(config)?
                .checked_add(Duration::from_secs(15))
                .ok_or_else(|| io::Error::other("soak mapper-age overflow"))?,
        ),
        VideoProfile::Adaptive(config)
        | VideoProfile::ImpairedAdaptive(config)
        | VideoProfile::CompetingAdaptive(config, _) => duration_ns(
            soak_duration_at_pacing(config, MAX_ADAPTIVE_PACING)?
                .checked_add(Duration::from_secs(15))
                .ok_or_else(|| io::Error::other("adaptive mapper-age overflow"))?,
        ),
    }
}

fn profile_competing_traffic(profile: VideoProfile) -> Option<CompetingTrafficConfig> {
    match profile {
        VideoProfile::CompetingFixed(_, traffic) | VideoProfile::CompetingAdaptive(_, traffic) => {
            Some(traffic)
        }
        VideoProfile::ScriptedRecovery
        | VideoProfile::Soak(_)
        | VideoProfile::Adaptive(_)
        | VideoProfile::ImpairedFixed(_)
        | VideoProfile::ImpairedAdaptive(_) => None,
        #[cfg(test)]
        VideoProfile::ControlStopFallback(_) => None,
    }
}

fn profile_completion_timeout(profile: VideoProfile) -> LabResult<Duration> {
    profile_competing_traffic(profile).map_or(Ok(CONTROL_TIMEOUT), |traffic| {
        traffic
            .duration
            .checked_add(CONTROL_TIMEOUT)
            .ok_or_else(|| io::Error::other("competing completion-timeout overflow").into())
    })
}

fn soak_nominal_duration(config: SoakConfig) -> LabResult<Duration> {
    soak_duration_at_pacing(config, config.packet_pacing)
}

fn soak_duration_at_pacing(config: SoakConfig, pacing: Duration) -> LabResult<Duration> {
    let total_packets = soak_expected_packets(config)?;
    pacing
        .checked_mul(u32::try_from(total_packets)?)
        .ok_or_else(|| io::Error::other("soak nominal-duration overflow").into())
}

fn soak_expected_packets(config: SoakConfig) -> LabResult<u64> {
    let fragments_per_frame = config
        .frame_bytes
        .div_ceil(fragment_data_limit(DATAGRAM_LIMIT)?);
    let measured_packets = u64::from(config.frame_count)
        .checked_mul(u64::try_from(fragments_per_frame)?)
        .ok_or_else(|| io::Error::other("soak packet-count overflow"))?;
    measured_packets
        .checked_add(1)
        .ok_or_else(|| io::Error::other("soak packet-count overflow").into())
}

fn duration_ns(duration: Duration) -> LabResult<DurationNs> {
    Ok(DurationNs::new(u64::try_from(duration.as_nanos())?))
}

fn elapsed_ns(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX)
}

fn synthetic_frame_length(frame_id: FrameId) -> usize {
    match frame_id.get() {
        1 => 4_096,
        2 => 5_200,
        3 => 6_000,
        4 => 4_500,
        _ => 1_024,
    }
}

fn make_synthetic_frame_with_length(frame_id: FrameId, frame_bytes: usize) -> Vec<u8> {
    (0..frame_bytes)
        .map(|index| synthetic_byte(frame_id, index))
        .collect()
}

fn verify_synthetic_frame(frame_id: FrameId, bytes: &[u8]) -> bool {
    verify_synthetic_frame_with_length(frame_id, bytes, synthetic_frame_length(frame_id))
}

fn verify_synthetic_frame_with_length(frame_id: FrameId, bytes: &[u8], frame_bytes: usize) -> bool {
    bytes.len() == frame_bytes
        && bytes
            .iter()
            .enumerate()
            .all(|(index, byte)| *byte == synthetic_byte(frame_id, index))
}

fn synthetic_byte(frame_id: FrameId, index: usize) -> u8 {
    let frame_term = frame_id.get().wrapping_mul(31);
    let index_term = u64::try_from(index).unwrap_or(u64::MAX).wrapping_mul(17);
    frame_term.wrapping_add(index_term).rem_euclid(251) as u8
}

fn receive_clock_response(
    udp: &mut UdpTransport,
    clock: &MonotonicClock,
    expected_sequence: Sequence,
    receive_buffer: &mut [u8; DATAGRAM_LIMIT],
) -> LabResult<Option<(ClockSyncResponse, TimestampNs)>> {
    let started = Instant::now();
    loop {
        if started.elapsed() >= DATAGRAM_TIMEOUT {
            return Ok(None);
        }
        let (bytes, t4) = match udp.try_receive_from(receive_buffer)? {
            ReceiveOutcome::Received { bytes, .. } => (bytes, clock.now()?),
            ReceiveOutcome::WouldBlock => {
                thread::sleep(POLL_PAUSE);
                continue;
            }
        };
        let envelope = match decode_message(&receive_buffer[..bytes]) {
            Ok(envelope) if envelope.session_id == SESSION => envelope,
            Ok(_) | Err(_) => {
                udp.record_invalid();
                continue;
            }
        };
        match envelope.message {
            Message::ClockSyncResponse(response) if response.sequence == expected_sequence => {
                udp.record_received(Channel::ClockSync, bytes);
                return Ok(Some((response, t4)));
            }
            Message::ClockSyncResponse(_) => udp.record_reordered(Channel::ClockSync),
            _ => udp.record_invalid(),
        }
    }
}

fn send_udp(
    udp: &mut UdpTransport,
    envelope: Envelope<'_>,
    channel: Channel,
    sequence: Sequence,
    target: SocketAddr,
    now: TimestampNs,
) -> LabResult<()> {
    let mut bytes = [0_u8; DATAGRAM_LIMIT];
    let written = encode_message(&envelope, &mut bytes)?;
    send_udp_bytes(
        udp,
        &bytes[..written],
        channel,
        envelope.session_id,
        sequence,
        target,
        now,
    )
}

fn send_udp_bytes(
    udp: &mut UdpTransport,
    bytes: &[u8],
    channel: Channel,
    session_id: SessionId,
    sequence: Sequence,
    target: SocketAddr,
    now: TimestampNs,
) -> LabResult<()> {
    send_udp_bytes_with_metadata(
        udp, bytes, channel, session_id, sequence, None, None, target, now,
    )
}

#[allow(clippy::too_many_arguments)]
fn send_udp_bytes_with_metadata(
    udp: &mut UdpTransport,
    bytes: &[u8],
    channel: Channel,
    session_id: SessionId,
    sequence: Sequence,
    frame_id: Option<FrameId>,
    deadline: Option<TimestampNs>,
    target: SocketAddr,
    now: TimestampNs,
) -> LabResult<()> {
    let started = Instant::now();
    loop {
        let packet = RealtimePacket {
            channel,
            session_id,
            sequence: sequence.get(),
            frame_id,
            deadline,
            bytes,
        };
        match udp.try_send_to(packet, target, now)? {
            SendOutcome::Sent { .. } => return Ok(()),
            SendOutcome::WouldBlock if started.elapsed() < DATAGRAM_TIMEOUT => {
                thread::sleep(POLL_PAUSE);
            }
            SendOutcome::WouldBlock => {
                return Err(io::Error::new(io::ErrorKind::TimedOut, "UDP send timed out").into());
            }
            SendOutcome::DroppedExpired => {
                return Err(io::Error::other("non-expiring lab packet was dropped").into());
            }
        }
    }
}

fn send_control(
    control: &mut TcpControlStream,
    envelope: Envelope<'_>,
    timeout: Duration,
) -> LabResult<()> {
    let mut bytes = [0_u8; CONTROL_FRAME_LIMIT];
    let written = encode_message(&envelope, &mut bytes)?;
    let started = Instant::now();
    let mut outcome = control.try_send(&bytes[..written])?;
    while outcome == ControlSendOutcome::Pending {
        if started.elapsed() >= timeout {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "control send timed out").into());
        }
        thread::sleep(POLL_PAUSE);
        outcome = control.poll_flush()?;
    }
    Ok(())
}

fn receive_control(control: &mut TcpControlStream, timeout: Duration) -> LabResult<Vec<u8>> {
    let started = Instant::now();
    loop {
        match control.try_receive()? {
            ControlReceiveOutcome::Frame(frame) => return Ok(frame.to_vec()),
            ControlReceiveOutcome::WouldBlock if started.elapsed() < timeout => {
                thread::sleep(POLL_PAUSE);
            }
            ControlReceiveOutcome::WouldBlock => {
                return Err(
                    io::Error::new(io::ErrorKind::TimedOut, "control receive timed out").into(),
                );
            }
        }
    }
}

fn summarize_latencies(samples: &[u64]) -> Option<LatencySummary> {
    if samples.is_empty() {
        return None;
    }
    let maximum_adjacent_jitter_ns = samples
        .windows(2)
        .map(|pair| pair[0].abs_diff(pair[1]))
        .max()
        .unwrap_or(0);
    let mut sorted = samples.to_vec();
    sorted.sort_unstable();
    Some(LatencySummary {
        minimum_ns: sorted[0],
        p50_ns: percentile(&sorted, 50),
        p95_ns: percentile(&sorted, 95),
        p99_ns: percentile(&sorted, 99),
        maximum_ns: sorted[sorted.len() - 1],
        maximum_adjacent_jitter_ns,
    })
}

fn percentile(sorted: &[u64], percentile: usize) -> u64 {
    let rank = (sorted.len() * percentile).div_ceil(100);
    let index = rank.saturating_sub(1).min(sorted.len() - 1);
    sorted[index]
}

fn capabilities() -> EndpointCapabilities {
    EndpointCapabilities {
        limits: Capabilities::new(4_096, 2_160, 120_000, 100_000_000)
            .expect("lab capability constants are nonzero"),
        codecs: CodecSet::EMPTY.with(CodecId::SYNTHETIC_LAB),
        features: CapabilityFlags::NONE,
    }
}

const fn current_version() -> ProtocolVersion {
    ProtocolVersion::new(PROTOCOL_MAJOR, PROTOCOL_MINOR)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use snail_core::{ClockDomain, TimestampNs};
    use snail_protocol::{Sequence, StreamId, VideoFeedback};

    use crate::traffic::CompetingTrafficConfig;

    use super::{
        feedback_counters_are_monotonic, post_admission_shortfall, run_competing_self_test,
        run_local_profile, run_self_test, run_soak_self_test, summarize_latencies,
        PacketImpairment, SoakConfig, VideoProfile, M4H_RECOVERY_PACING,
    };

    fn feedback(sequence: u32) -> VideoFeedback {
        VideoFeedback {
            sequence: Sequence::new(sequence),
            stream_id: StreamId::new(1).expect("one is a valid stream ID"),
            observed_time: TimestampNs::new(ClockDomain::Headset, u64::from(sequence) + 10),
            expected_packets: 100,
            received_packets: 99,
            packet_shortfall: 1,
            duplicate_packets: 0,
            reordered_packets: 0,
            completed_frames: 5,
            dropped_frames: 1,
            maximum_sequence_gap: 1,
        }
    }

    #[test]
    fn percentile_summary_keeps_tail_and_jitter_visible() {
        let summary = summarize_latencies(&[10, 12, 11, 100]).expect("samples are nonempty");
        assert_eq!(summary.minimum_ns, 10);
        assert_eq!(summary.p95_ns, 100);
        assert_eq!(summary.p99_ns, 100);
        assert_eq!(summary.maximum_ns, 100);
        assert_eq!(summary.maximum_adjacent_jitter_ns, 89);
    }

    #[test]
    fn localhost_session_converges_without_hardware() {
        run_self_test(8).expect("localhost baseline must converge");
    }

    #[test]
    fn soak_configuration_enforces_bounded_resources() {
        assert!(SoakConfig::new(1, 1, 1).is_ok());
        assert!(SoakConfig::new(10_000, 60 * 1024, 10_000).is_ok());
        assert!(SoakConfig::new(0, 1, 1).is_err());
        assert!(SoakConfig::new(10_001, 1, 1).is_err());
        assert!(SoakConfig::new(1, 0, 1).is_err());
        assert!(SoakConfig::new(1, 60 * 1024 + 1, 1).is_err());
        assert!(SoakConfig::new(1, 1, 0).is_err());
        assert!(SoakConfig::new(1, 1, 10_001).is_err());
    }

    #[test]
    fn controlled_impairment_is_rate_sensitive_and_protects_terminal_marker() {
        let impairment = PacketImpairment::M4hRateGate;
        let fast_pacing = Duration::from_micros(100);
        let omissions = (0..1_024_u32)
            .filter(|sequence| impairment.omits(Sequence::new(*sequence), fast_pacing, false))
            .count();
        assert_eq!(omissions, 8);
        assert!(!impairment.omits(Sequence::new(127), M4H_RECOVERY_PACING, false));
        assert!(!impairment.omits(Sequence::new(127), fast_pacing, true));
        assert!(!PacketImpairment::None.omits(Sequence::new(127), fast_pacing, false));
    }

    #[test]
    fn feedback_replacement_rejects_cumulative_counter_regression() {
        let previous = feedback(1);
        let current = feedback(2);
        assert!(feedback_counters_are_monotonic(previous, current));
        assert!(!feedback_counters_are_monotonic(
            previous,
            VideoFeedback {
                received_packets: previous.received_packets - 1,
                ..current
            }
        ));
        assert!(feedback_counters_are_monotonic(
            previous,
            VideoFeedback {
                packet_shortfall: 0,
                ..current
            }
        ));
    }

    #[test]
    fn post_admission_shortfall_excludes_receiver_duplicates() {
        assert_eq!(
            post_admission_shortfall(
                100,
                VideoFeedback {
                    received_packets: 99,
                    duplicate_packets: 2,
                    ..feedback(1)
                }
            ),
            3
        );
        assert_eq!(post_admission_shortfall(98, feedback(1)), 0);
    }

    #[test]
    fn localhost_sustained_video_preserves_all_frames() {
        let config = SoakConfig::new(20, 4_096, 50).expect("test soak constants are valid");
        run_soak_self_test(8, config).expect("localhost sustained video must converge");
    }

    #[test]
    fn localhost_competing_flow_has_separate_bounded_accounting() {
        let video = SoakConfig::new(20, 4_096, 50).expect("test soak constants are valid");
        let traffic = CompetingTrafficConfig::new(1, 256, 500, 100)
            .expect("test traffic constants are valid");
        run_competing_self_test(8, video, traffic)
            .expect("localhost competing traffic must converge");
    }

    #[test]
    fn reliable_stream_stop_recovers_a_lost_datagram_terminal() {
        let config = SoakConfig::new(20, 4_096, 50).expect("test soak constants are valid");
        let (server, client) = run_local_profile(8, VideoProfile::ControlStopFallback(config))
            .expect("reliable control fallback must complete the session");

        assert!(client.video_ended_by_control_stop);
        assert_eq!(client.synthetic_frames_completed, 20);
        assert_eq!(client.video_packet_shortfall, 1);
        assert_eq!(client.assembly_metrics.retained_storage_bytes, 0);
        assert_eq!(server.intentionally_omitted_video_packets, 1);
        assert_eq!(server.latest_reported_post_admission_shortfall, Some(0));
        assert!(server.video_feedback_snapshots_accepted >= 3);
    }
}
