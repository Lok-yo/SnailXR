//! Minimal socket composition root for the M6 Quest tracking receiver.

use std::io;
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use snail_core::{Capabilities, SessionId, TimestampNs};
use snail_local_ipc::SystemMonotonicClock;
use snail_protocol::{
    decode_message, encode_message, negotiate_version, CapabilityFlags, CodecSet, Disconnect,
    DisconnectReason, EndpointCapabilities, Envelope, Message, ProtocolVersion, Sequence,
    ServerHello, HEADER_LEN, MAX_CONTROL_PAYLOAD_BYTES, MAX_TRACKING_PAYLOAD_BYTES,
};
use snail_runtime::TrackingSink;
use snail_transport::{
    Channel, ControlReceiveOutcome, ControlSendOutcome, RealtimePacket, ReceiveOutcome,
    SendOutcome, TcpControlStream, TransportError, TransportMetrics, UdpTransport,
};

use crate::receiver::{
    DatagramOutcome, ReceiverConfig, ReceiverError, SessionReport, TrackingReceiver,
};
use crate::runtime_bridge::{RuntimeBridgeReport, RuntimeTrackingBridge};

const CONTROL_FRAME_LIMIT: usize = HEADER_LEN + MAX_CONTROL_PAYLOAD_BYTES;
const DATAGRAM_LIMIT: usize = HEADER_LEN + MAX_TRACKING_PAYLOAD_BYTES;
const MAX_DATAGRAMS_PER_TICK: usize = 64;

/// Explicit addresses and finite lifetime limits for the M6 server.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ServerConfig {
    pub control_bind: SocketAddr,
    pub realtime_bind: SocketAddr,
    pub run_duration: Duration,
    pub handshake_timeout: Duration,
    pub peer_timeout: Duration,
    pub poll_interval: Duration,
    pub receiver: ReceiverConfig,
}

impl ServerConfig {
    /// Creates the default M6 receiver profile. No endpoint is inferred.
    pub fn m6(control_bind: SocketAddr, realtime_bind: SocketAddr, run_duration: Duration) -> Self {
        Self {
            control_bind,
            realtime_bind,
            run_duration,
            handshake_timeout: Duration::from_secs(2),
            peer_timeout: Duration::from_secs(3),
            poll_interval: Duration::from_millis(1),
            receiver: ReceiverConfig::m6(),
        }
    }

    fn validate(self) -> Result<Self, ServerError> {
        for (name, value) in [
            ("run_duration", self.run_duration),
            ("handshake_timeout", self.handshake_timeout),
            ("peer_timeout", self.peer_timeout),
            ("poll_interval", self.poll_interval),
        ] {
            if value.is_zero() {
                return Err(ServerError::InvalidConfiguration(name));
            }
        }
        if self.control_bind.is_ipv4() != self.realtime_bind.is_ipv4() {
            return Err(ServerError::InvalidConfiguration(
                "control/realtime address family",
            ));
        }
        self.receiver.validate()?;
        Ok(self)
    }
}

/// Actual endpoints after binding, including operating-system-selected ports.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BoundEndpoints {
    pub control: SocketAddr,
    pub realtime: SocketAddr,
}

/// Why one accepted session stopped.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SessionEndReason {
    PeerRequested,
    ControlClosed,
    PeerTimedOut,
    ServerDurationElapsed,
    LocalSourceStopped,
}

/// Bounded result for the most recently completed session.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CompletedSessionReport {
    pub client_name: String,
    pub control_peer: SocketAddr,
    pub invalid_control_frames: u64,
    pub end_reason: SessionEndReason,
    pub receiver: SessionReport,
    /// Present only when the M9 runtime handoff is enabled.
    pub runtime_bridge: Option<RuntimeBridgeReport>,
}

/// Final bounded report for one server process run.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ServerReport {
    pub endpoints: BoundEndpoints,
    pub handshake_attempts: u64,
    pub handshake_rejections: u64,
    pub sessions_established: u64,
    pub sessions_timed_out: u64,
    pub datagrams_without_active_session: u64,
    pub transport: TransportMetrics,
    pub last_session: Option<CompletedSessionReport>,
    pub elapsed_ns: u64,
}

/// Bound M6 server. Binding is separate so tests and operators can inspect ports first.
pub struct M6Server {
    config: ServerConfig,
    listener: TcpListener,
    udp: UdpTransport,
    endpoints: BoundEndpoints,
    clock: SystemMonotonicClock,
    session_ids: SessionIdGenerator,
}

impl M6Server {
    /// Binds the explicit TCP control and UDP realtime endpoints.
    pub fn bind(config: ServerConfig) -> Result<Self, ServerError> {
        let config = config.validate()?;
        let listener = TcpListener::bind(config.control_bind)?;
        listener.set_nonblocking(true)?;
        let udp = UdpTransport::bind(config.realtime_bind, DATAGRAM_LIMIT)?;
        let endpoints = BoundEndpoints {
            control: listener.local_addr()?,
            realtime: udp.local_address()?,
        };
        Ok(Self {
            config,
            listener,
            udp,
            endpoints,
            clock: SystemMonotonicClock,
            session_ids: SessionIdGenerator::new(),
        })
    }

    /// Returns the endpoints before entering the run loop.
    pub const fn endpoints(&self) -> BoundEndpoints {
        self.endpoints
    }

    /// Accepts sequential sessions until the explicit process-run duration expires.
    pub fn run(self) -> Result<ServerReport, ServerError> {
        self.run_inner(None)
    }

    /// Runs the M6 receiver with a nonblocking PC runtime tracking sink.
    pub fn run_with_runtime(
        self,
        runtime: &mut dyn TrackingSink,
    ) -> Result<ServerReport, ServerError> {
        runtime.clear_tracking();
        self.run_inner(Some(runtime))
    }

    fn run_inner(
        mut self,
        mut runtime: Option<&mut dyn TrackingSink>,
    ) -> Result<ServerReport, ServerError> {
        let started = Instant::now();
        let mut report = ServerReport {
            endpoints: self.endpoints,
            handshake_attempts: 0,
            handshake_rejections: 0,
            sessions_established: 0,
            sessions_timed_out: 0,
            datagrams_without_active_session: 0,
            transport: TransportMetrics::default(),
            last_session: None,
            elapsed_ns: 0,
        };

        while started.elapsed() < self.config.run_duration {
            self.drain_idle_datagrams(&mut report)?;
            match self.listener.accept() {
                Ok((stream, peer)) => {
                    report.handshake_attempts = report.handshake_attempts.saturating_add(1);
                    match self.handshake(stream, peer, started) {
                        Ok(handshake) => {
                            report.sessions_established =
                                report.sessions_established.saturating_add(1);
                            let completed = match runtime.as_mut() {
                                Some(sink) => {
                                    self.run_session(handshake, started, Some(&mut **sink))?
                                }
                                None => self.run_session(handshake, started, None)?,
                            };
                            if completed.end_reason == SessionEndReason::PeerTimedOut {
                                report.sessions_timed_out =
                                    report.sessions_timed_out.saturating_add(1);
                            }
                            report.last_session = Some(completed);
                        }
                        Err(HandshakeError::Rejected) => {
                            report.handshake_rejections =
                                report.handshake_rejections.saturating_add(1);
                        }
                        Err(HandshakeError::Server(error)) => return Err(error),
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    std::thread::sleep(self.config.poll_interval);
                }
                Err(error) => return Err(error.into()),
            }
        }

        report.transport = self.udp.metrics();
        report.elapsed_ns = elapsed_ns(started);
        Ok(report)
    }

    fn handshake(
        &mut self,
        stream: TcpStream,
        peer: SocketAddr,
        server_started: Instant,
    ) -> Result<Handshake, HandshakeError> {
        let mut control = TcpControlStream::from_stream(stream, CONTROL_FRAME_LIMIT)
            .map_err(ServerError::from)
            .map_err(HandshakeError::Server)?;
        let handshake_started = Instant::now();
        let hello = loop {
            if handshake_started.elapsed() >= self.config.handshake_timeout
                || server_started.elapsed() >= self.config.run_duration
            {
                return Err(HandshakeError::Rejected);
            }
            match control.try_receive() {
                Ok(ControlReceiveOutcome::Frame(frame)) => {
                    let Ok(envelope) = decode_message(frame) else {
                        return Err(HandshakeError::Rejected);
                    };
                    let Message::ClientHello(message) = envelope.message else {
                        return Err(HandshakeError::Rejected);
                    };
                    let Some(version) = negotiate_version(envelope.version) else {
                        return Err(HandshakeError::Rejected);
                    };
                    if message.version != envelope.version
                        || !message
                            .capabilities
                            .features
                            .contains(CapabilityFlags::HEAD_POSE)
                    {
                        return Err(HandshakeError::Rejected);
                    }
                    break OwnedClientHello {
                        version,
                        sequence: message.sequence,
                        client_name: message.client_name.to_owned(),
                        capabilities: message.capabilities,
                    };
                }
                Ok(ControlReceiveOutcome::WouldBlock) => {
                    std::thread::sleep(self.config.poll_interval);
                }
                Err(TransportError::ConnectionClosed) => return Err(HandshakeError::Rejected),
                Err(error) => return Err(HandshakeError::Server(error.into())),
            }
        };

        let session_id = self.session_ids.next().map_err(HandshakeError::Server)?;
        let server_capabilities = server_capabilities();
        let negotiated_features = hello
            .capabilities
            .features
            .intersection(server_capabilities.features);
        let response = Envelope {
            version: hello.version,
            session_id,
            message: Message::ServerHello(ServerHello {
                sequence: hello.sequence,
                accepted_version: hello.version,
                session_id,
                capabilities: server_capabilities,
            }),
        };
        send_control(
            &mut control,
            response,
            self.config.handshake_timeout,
            self.config.poll_interval,
        )
        .map_err(HandshakeError::Server)?;
        let receiver = TrackingReceiver::new_negotiated(
            self.config.receiver,
            hello.version,
            session_id,
            peer.ip(),
            negotiated_features,
        )
        .map_err(ServerError::from)
        .map_err(HandshakeError::Server)?;
        Ok(Handshake {
            version: hello.version,
            control,
            control_peer: peer,
            client_name: hello.client_name,
            session_id,
            receiver,
        })
    }

    fn run_session(
        &mut self,
        session: Handshake,
        server_started: Instant,
        runtime: Option<&mut dyn TrackingSink>,
    ) -> Result<CompletedSessionReport, ServerError> {
        match runtime {
            Some(sink) => {
                let mut bridge = RuntimeTrackingBridge::default();
                bridge.begin(sink);
                let mut result = self.run_session_inner(
                    session,
                    server_started,
                    Some((&mut bridge, &mut *sink)),
                );
                bridge.end(sink);
                if let Ok(ref mut completed) = result {
                    completed.runtime_bridge = Some(bridge.report());
                }
                result
            }
            None => self.run_session_inner(session, server_started, None),
        }
    }

    fn run_session_inner(
        &mut self,
        mut session: Handshake,
        server_started: Instant,
        mut runtime: Option<(&mut RuntimeTrackingBridge, &mut dyn TrackingSink)>,
    ) -> Result<CompletedSessionReport, ServerError> {
        let mut receive_buffer = [0_u8; DATAGRAM_LIMIT];
        let mut last_valid_peer_activity = Instant::now();
        let mut invalid_control_frames = 0_u64;
        let end_reason = loop {
            if server_started.elapsed() >= self.config.run_duration {
                let _ = send_disconnect(&mut session.control, session.version, session.session_id);
                break SessionEndReason::ServerDurationElapsed;
            }

            match session.control.try_receive() {
                Ok(ControlReceiveOutcome::Frame(frame)) => {
                    let valid_disconnect = decode_message(frame).is_ok_and(|envelope| {
                        envelope.version == session.version
                            && envelope.session_id == session.session_id
                            && matches!(envelope.message, Message::Disconnect(_))
                    });
                    if valid_disconnect {
                        break SessionEndReason::PeerRequested;
                    }
                    invalid_control_frames = invalid_control_frames.saturating_add(1);
                }
                Ok(ControlReceiveOutcome::WouldBlock) => {}
                Err(TransportError::ConnectionClosed) => {
                    break SessionEndReason::ControlClosed;
                }
                Err(error) => return Err(error.into()),
            }

            let now = self.clock.now()?;
            session.receiver.tick(now)?;
            for _ in 0..MAX_DATAGRAMS_PER_TICK {
                let received = self.udp.try_receive_from(&mut receive_buffer)?;
                let ReceiveOutcome::Received { bytes, peer } = received else {
                    break;
                };
                let received_at = self.clock.now()?;
                let outcome = match session.receiver.receive_datagram(
                    peer,
                    &receive_buffer[..bytes],
                    received_at,
                ) {
                    Ok(outcome) => outcome,
                    Err(_) => {
                        session.receiver.record_invalid_datagram();
                        self.udp.record_invalid();
                        continue;
                    }
                };
                if let Some(channel) = outcome.channel() {
                    self.udp.record_received(channel, bytes);
                    last_valid_peer_activity = Instant::now();
                } else {
                    self.udp.record_invalid();
                }

                match outcome {
                    DatagramOutcome::Rejected | DatagramOutcome::Accepted(_) => {}
                    DatagramOutcome::DuplicateTracking => {
                        self.udp.record_duplicate(Channel::Tracking);
                    }
                    DatagramOutcome::ReorderedTracking => {
                        self.udp.record_reordered(Channel::Tracking);
                    }
                    DatagramOutcome::ClockResponse(directive) => {
                        let t3 = self.clock.now()?;
                        let response = session.receiver.clock_response(directive, t3)?;
                        let outcome = send_realtime(
                            &mut self.udp,
                            peer,
                            session.version,
                            session.session_id,
                            Channel::ClockSync,
                            response.sequence,
                            Message::ClockSyncResponse(response),
                            t3,
                        )?;
                        match outcome {
                            SendOutcome::Sent { .. } => {
                                session.receiver.record_clock_response_sent(response);
                            }
                            SendOutcome::WouldBlock => {
                                session.receiver.record_clock_response_would_block();
                            }
                            SendOutcome::DroppedExpired => {
                                unreachable!("clock responses do not carry a deadline")
                            }
                        }
                    }
                }
            }

            if let Some((bridge, sink)) = runtime.as_mut() {
                bridge.poll(session.session_id, session.receiver.latest(), &mut **sink);
            }

            if last_valid_peer_activity.elapsed() >= self.config.peer_timeout {
                let _ = send_disconnect_with_reason(
                    &mut session.control,
                    session.version,
                    session.session_id,
                    DisconnectReason::Timeout,
                );
                break SessionEndReason::PeerTimedOut;
            }
            std::thread::sleep(self.config.poll_interval);
        };

        let now = self.clock.now()?;
        session.receiver.tick(now)?;
        Ok(CompletedSessionReport {
            client_name: session.client_name,
            control_peer: session.control_peer,
            invalid_control_frames,
            end_reason,
            receiver: session.receiver.report(now)?,
            runtime_bridge: None,
        })
    }

    fn drain_idle_datagrams(&mut self, report: &mut ServerReport) -> Result<(), ServerError> {
        let mut receive_buffer = [0_u8; DATAGRAM_LIMIT];
        for _ in 0..MAX_DATAGRAMS_PER_TICK {
            match self.udp.try_receive_from(&mut receive_buffer)? {
                ReceiveOutcome::Received { .. } => {
                    self.udp.record_invalid();
                    report.datagrams_without_active_session =
                        report.datagrams_without_active_session.saturating_add(1);
                }
                ReceiveOutcome::WouldBlock => break,
            }
        }
        Ok(())
    }
}

struct Handshake {
    version: ProtocolVersion,
    control: TcpControlStream,
    control_peer: SocketAddr,
    client_name: String,
    session_id: SessionId,
    receiver: TrackingReceiver,
}

struct OwnedClientHello {
    version: ProtocolVersion,
    sequence: Sequence,
    client_name: String,
    capabilities: EndpointCapabilities,
}

enum HandshakeError {
    Rejected,
    Server(ServerError),
}

struct SessionIdGenerator {
    seed: u128,
    counter: u64,
}

impl SessionIdGenerator {
    fn new() -> Self {
        let time = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |duration| duration.as_nanos());
        let process = u128::from(std::process::id()) << 96;
        let seed = (time ^ process).max(1);
        Self { seed, counter: 0 }
    }

    fn next(&mut self) -> Result<SessionId, ServerError> {
        loop {
            self.counter = self
                .counter
                .checked_add(1)
                .ok_or(ServerError::SessionIdExhausted)?;
            let candidate = self.seed ^ u128::from(self.counter);
            if candidate != 0 {
                return Ok(SessionId::new(candidate));
            }
        }
    }
}

fn server_capabilities() -> EndpointCapabilities {
    EndpointCapabilities {
        limits: Capabilities::new(1, 1, 120_000, 1)
            .expect("M6 tracking capability constants are nonzero"),
        codecs: CodecSet::EMPTY,
        features: CapabilityFlags::HEAD_POSE.union(CapabilityFlags::PRIMARY_CONTROLLER_POSE),
    }
}

fn send_control(
    control: &mut TcpControlStream,
    envelope: Envelope<'_>,
    timeout: Duration,
    poll_interval: Duration,
) -> Result<(), ServerError> {
    let mut bytes = [0_u8; CONTROL_FRAME_LIMIT];
    let written = encode_message(&envelope, &mut bytes)?;
    let started = Instant::now();
    let mut outcome = control.try_send(&bytes[..written])?;
    while outcome == ControlSendOutcome::Pending {
        if started.elapsed() >= timeout {
            return Err(ServerError::ControlSendTimeout);
        }
        std::thread::sleep(poll_interval);
        outcome = control.poll_flush()?;
    }
    Ok(())
}

fn send_disconnect(
    control: &mut TcpControlStream,
    version: ProtocolVersion,
    session_id: SessionId,
) -> Result<(), ServerError> {
    send_disconnect_with_reason(control, version, session_id, DisconnectReason::Requested)
}

fn send_disconnect_with_reason(
    control: &mut TcpControlStream,
    version: ProtocolVersion,
    session_id: SessionId,
    reason: DisconnectReason,
) -> Result<(), ServerError> {
    send_control(
        control,
        Envelope {
            version,
            session_id,
            message: Message::Disconnect(Disconnect {
                sequence: Sequence::new(1),
                reason,
            }),
        },
        Duration::from_millis(50),
        Duration::from_millis(1),
    )
}

#[allow(clippy::too_many_arguments)]
fn send_realtime(
    udp: &mut UdpTransport,
    peer: SocketAddr,
    version: ProtocolVersion,
    session_id: SessionId,
    channel: Channel,
    sequence: Sequence,
    message: Message<'_>,
    now: TimestampNs,
) -> Result<SendOutcome, ServerError> {
    let mut bytes = [0_u8; DATAGRAM_LIMIT];
    let written = encode_message(
        &Envelope {
            version,
            session_id,
            message,
        },
        &mut bytes,
    )?;
    Ok(udp.try_send_to(
        RealtimePacket {
            channel,
            session_id,
            sequence: sequence.get(),
            frame_id: None,
            deadline: None,
            bytes: &bytes[..written],
        },
        peer,
        now,
    )?)
}

fn elapsed_ns(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX)
}

/// Fatal binding, clock, encoding, or bounded-transport error.
#[derive(Debug)]
pub enum ServerError {
    InvalidConfiguration(&'static str),
    SessionIdExhausted,
    FrameIdExhausted,
    ControlSendTimeout,
    Io(io::Error),
    ProtocolEncode(snail_protocol::EncodeError),
    Transport(TransportError),
    Timing(snail_timing::MonotonicClockError),
    Receiver(ReceiverError),
}

impl core::fmt::Display for ServerError {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::InvalidConfiguration(field) => write!(formatter, "invalid server {field}"),
            Self::SessionIdExhausted => formatter.write_str("session identifier space exhausted"),
            Self::FrameIdExhausted => formatter.write_str("frame identifier space exhausted"),
            Self::ControlSendTimeout => formatter.write_str("bounded control send timed out"),
            Self::Io(error) => error.fmt(formatter),
            Self::ProtocolEncode(error) => error.fmt(formatter),
            Self::Transport(error) => error.fmt(formatter),
            Self::Timing(error) => error.fmt(formatter),
            Self::Receiver(error) => error.fmt(formatter),
        }
    }
}

impl std::error::Error for ServerError {}

/// Operator-facing explanation for common host bind and transport failures.
pub fn format_operator_error(error: &ServerError) -> String {
    match error {
        ServerError::Io(io_error) => format_bind_io_error(io_error),
        ServerError::Transport(TransportError::Io(io_error)) => format_bind_io_error(io_error),
        other => other.to_string(),
    }
}

/// Formats common socket bind `io::Error` kinds with actionable CLI hints.
pub fn format_bind_io_error(error: &io::Error) -> String {
    match error.kind() {
        io::ErrorKind::AddrInUse => format!(
            "bind failed: address already in use ({error})\n\
hint: another snail-server (or process) holds the control/realtime port; \
pick free ports or stop the other listener"
        ),
        io::ErrorKind::PermissionDenied => format!(
            "bind failed: permission denied ({error})\n\
hint: ports below 1024 require privileges, and IPC parent dirs require mode 0700"
        ),
        io::ErrorKind::AddrNotAvailable => format!(
            "bind failed: address not available ({error})\n\
hint: bind the PC's Wi-Fi IPv4 (or 0.0.0.0), not the Quest address; \
0.0.0.0 is listen-only and must not be copied into snailxr_m6_endpoints.conf"
        ),
        _ => format!("bind/io failed: {error}"),
    }
}

impl From<io::Error> for ServerError {
    fn from(value: io::Error) -> Self {
        Self::Io(value)
    }
}

impl From<snail_protocol::EncodeError> for ServerError {
    fn from(value: snail_protocol::EncodeError) -> Self {
        Self::ProtocolEncode(value)
    }
}

impl From<TransportError> for ServerError {
    fn from(value: TransportError) -> Self {
        Self::Transport(value)
    }
}

impl From<snail_timing::MonotonicClockError> for ServerError {
    fn from(value: snail_timing::MonotonicClockError) -> Self {
        Self::Timing(value)
    }
}

impl From<ReceiverError> for ServerError {
    fn from(value: ReceiverError) -> Self {
        Self::Receiver(value)
    }
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpStream, UdpSocket};
    use std::thread;
    use std::time::{Duration, Instant};

    use snail_core::{Capabilities, ClockDomain, DurationNs, Pose, SessionId, TimestampNs};
    use snail_protocol::{
        current_version, decode_message, encode_message, CapabilityFlags, ClientHello,
        ClockSyncComplete, ClockSyncRequest, CodecSet, Disconnect, DisconnectReason,
        EndpointCapabilities, Envelope, Message, PoseFlags, ProtocolVersion, Sequence, TrackedPose,
        TrackingPacket, HEADER_LEN, MAX_TRACKING_PAYLOAD_BYTES,
    };
    use snail_runtime::MockRuntime;
    use snail_timing::ClockSyncConfig;
    use snail_transport::{ControlReceiveOutcome, TcpControlStream};

    use super::{
        format_operator_error, send_control, M6Server, ServerConfig, ServerError, SessionEndReason,
        CONTROL_FRAME_LIMIT,
    };

    #[test]
    fn operator_error_explains_addr_in_use_and_permission_denied() {
        let addr_in_use = ServerError::Io(io::Error::new(
            io::ErrorKind::AddrInUse,
            "Address already in use (os error 98)",
        ));
        let hint = format_operator_error(&addr_in_use);
        assert!(hint.contains("address already in use"), "{hint}");
        assert!(
            hint.contains("free ports") || hint.contains("other listener"),
            "{hint}"
        );

        let perm = ServerError::Io(io::Error::new(io::ErrorKind::PermissionDenied, "EACCES"));
        let hint = format_operator_error(&perm);
        assert!(hint.contains("0700"), "{hint}");
    }

    fn localhost() -> SocketAddr {
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)
    }

    #[test]
    fn pc_process_rejects_stale_reordered_and_prior_generation_data() {
        let mut config = ServerConfig::m6(localhost(), localhost(), Duration::from_millis(450));
        config.handshake_timeout = Duration::from_millis(200);
        config.peer_timeout = Duration::from_millis(300);
        config.receiver.tracking_stale_after = DurationNs::new(500_000_000);
        config.receiver.clock_sync =
            ClockSyncConfig::new(4, 1, DurationNs::new(100_000_000)).unwrap();
        let server = M6Server::bind(config).expect("localhost endpoints bind");
        let endpoints = server.endpoints();
        let server_thread = thread::spawn(move || server.run().expect("server run succeeds"));

        let stream = TcpStream::connect(endpoints.control).expect("control connects");
        let mut control = TcpControlStream::from_stream(stream, CONTROL_FRAME_LIMIT)
            .expect("client control wraps");
        send_control(
            &mut control,
            Envelope {
                version: current_version(),
                session_id: SessionId::new(0),
                message: Message::ClientHello(ClientHello {
                    sequence: Sequence::new(0),
                    version: current_version(),
                    client_name: "m6-process-test",
                    capabilities: tracking_capabilities(),
                }),
            },
            Duration::from_millis(200),
            Duration::from_millis(1),
        )
        .expect("client hello sends");
        let session_id = receive_server_hello(&mut control);

        let udp = UdpSocket::bind(localhost()).expect("client UDP binds");
        udp.set_read_timeout(Some(Duration::from_millis(200)))
            .unwrap();
        let stale_session = SessionId::new(session_id.get().wrapping_add(1));
        send_datagram(
            &udp,
            endpoints.realtime,
            stale_session,
            Message::Tracking(tracking(0, 1_000_000, 1)),
        );

        let t1 = TimestampNs::new(ClockDomain::Headset, 1_000_000_000);
        send_datagram(
            &udp,
            endpoints.realtime,
            session_id,
            Message::ClockSyncRequest(ClockSyncRequest {
                sequence: Sequence::new(0),
                t1,
            }),
        );
        let response = receive_clock_response(&udp, session_id);
        send_datagram(
            &udp,
            endpoints.realtime,
            session_id,
            Message::ClockSyncComplete(ClockSyncComplete {
                sequence: response.sequence,
                t1: response.t1,
                t2: response.t2,
                t3: response.t3,
                t4: TimestampNs::new(ClockDomain::Headset, 1_100_000_000),
            }),
        );

        for packet in [
            tracking(1, 1_110_000_000, 1),
            tracking(1, 1_120_000_000, 1),
            tracking(0, 1_130_000_000, 1),
            tracking(3, 1_140_000_000, 1),
            tracking(4, 1_150_000_000, 2),
        ] {
            send_datagram(
                &udp,
                endpoints.realtime,
                session_id,
                Message::Tracking(packet),
            );
        }
        let changed_source = UdpSocket::bind(localhost()).expect("second UDP source binds");
        send_datagram(
            &changed_source,
            endpoints.realtime,
            session_id,
            Message::Tracking(tracking(5, 1_160_000_000, 2)),
        );

        thread::sleep(Duration::from_millis(60));
        send_control(
            &mut control,
            Envelope {
                version: current_version(),
                session_id,
                message: Message::Disconnect(Disconnect {
                    sequence: Sequence::new(1),
                    reason: DisconnectReason::Requested,
                }),
            },
            Duration::from_millis(200),
            Duration::from_millis(1),
        )
        .expect("disconnect sends");

        let report = server_thread.join().expect("server thread joins");
        assert_eq!(report.handshake_attempts, 1);
        assert_eq!(report.sessions_established, 1);
        let session = report.last_session.expect("one session completed");
        assert_eq!(session.end_reason, SessionEndReason::PeerRequested);
        assert_eq!(session.receiver.tracking_received, 5);
        assert_eq!(session.receiver.tracking_accepted, 3);
        assert_eq!(session.receiver.tracking_duplicates, 1);
        assert_eq!(session.receiver.tracking_reordered, 1);
        assert_eq!(session.receiver.tracking_sequence_gaps, 1);
        assert_eq!(session.receiver.reference_generation_changes, 1);
        assert_eq!(session.receiver.mapping_resets, 1);
        assert_eq!(session.receiver.last_tracking_sequence, Some(4));
        assert_eq!(session.receiver.last_reference_generation, Some(2));
        assert!(!session.receiver.mapping.valid);
        assert_eq!(session.receiver.invalid_datagrams, 2);
        assert_eq!(
            report
                .transport
                .channel(snail_transport::Channel::Tracking)
                .duplicates,
            1
        );
        assert_eq!(
            report
                .transport
                .channel(snail_transport::Channel::Tracking)
                .reordered,
            1
        );
    }

    #[test]
    fn mapped_tracking_reaches_mock_runtime_and_disconnect_clears_it() {
        let mut config = ServerConfig::m6(localhost(), localhost(), Duration::from_millis(400));
        config.handshake_timeout = Duration::from_millis(200);
        config.peer_timeout = Duration::from_millis(300);
        config.receiver.clock_sync =
            ClockSyncConfig::new(4, 1, DurationNs::new(100_000_000)).unwrap();
        let server = M6Server::bind(config).unwrap();
        let endpoints = server.endpoints();
        let server_thread = thread::spawn(move || {
            let mut runtime = MockRuntime::default();
            let report = server.run_with_runtime(&mut runtime).unwrap();
            (report, runtime.report())
        });

        let stream = TcpStream::connect(endpoints.control).unwrap();
        let mut control = TcpControlStream::from_stream(stream, CONTROL_FRAME_LIMIT).unwrap();
        send_control(
            &mut control,
            Envelope {
                version: current_version(),
                session_id: SessionId::new(0),
                message: Message::ClientHello(ClientHello {
                    sequence: Sequence::new(0),
                    version: current_version(),
                    client_name: "m9-mock-test",
                    capabilities: tracking_capabilities(),
                }),
            },
            Duration::from_millis(200),
            Duration::from_millis(1),
        )
        .unwrap();
        let session_id = receive_server_hello(&mut control);
        let udp = UdpSocket::bind(localhost()).unwrap();
        udp.set_read_timeout(Some(Duration::from_millis(200)))
            .unwrap();
        let t1 = TimestampNs::new(ClockDomain::Headset, 100_000_000);
        send_datagram(
            &udp,
            endpoints.realtime,
            session_id,
            Message::ClockSyncRequest(ClockSyncRequest {
                sequence: Sequence::new(0),
                t1,
            }),
        );
        let response = receive_clock_response(&udp, session_id);
        let server_processing_ns = response.t3.as_nanos() - response.t2.as_nanos();
        let t4_ns = t1.as_nanos() + server_processing_ns + 2_000_000;
        send_datagram(
            &udp,
            endpoints.realtime,
            session_id,
            Message::ClockSyncComplete(ClockSyncComplete {
                sequence: response.sequence,
                t1: response.t1,
                t2: response.t2,
                t3: response.t3,
                t4: TimestampNs::new(ClockDomain::Headset, t4_ns),
            }),
        );
        thread::sleep(Duration::from_millis(5));
        send_datagram(
            &udp,
            endpoints.realtime,
            session_id,
            Message::Tracking(tracking(7, t4_ns + 1_000_000, 1)),
        );
        thread::sleep(Duration::from_millis(30));
        send_control(
            &mut control,
            Envelope {
                version: current_version(),
                session_id,
                message: Message::Disconnect(Disconnect {
                    sequence: Sequence::new(1),
                    reason: DisconnectReason::Requested,
                }),
            },
            Duration::from_millis(200),
            Duration::from_millis(1),
        )
        .unwrap();

        let (report, mock_report) = server_thread.join().unwrap();
        let bridge = report.last_session.unwrap().runtime_bridge.unwrap();
        assert_eq!(bridge.submitted, 1);
        assert_eq!(bridge.unmapped, 0);
        assert_eq!(mock_report.accepted, 1);
        assert_eq!(mock_report.last_sequence, Some(7));
        assert!(!mock_report.tracking_retained);
    }

    #[test]
    fn mapped_wire_tracking_is_observed_without_activating_a_calibration() {
        let mut config = ServerConfig::m6(localhost(), localhost(), Duration::from_millis(400));
        config.receiver.clock_sync =
            ClockSyncConfig::new(4, 1, DurationNs::new(100_000_000)).unwrap();
        let server = M6Server::bind(config).unwrap();
        let endpoints = server.endpoints();
        let server_thread = thread::spawn(move || {
            // Lab scheduling tolerance only; the production observer uses 50 ms.
            let mut observer = crate::CalibrationObserver::new(snail_runtime::CalibrationPolicy {
                max_sample_age: DurationNs::new(500_000_000),
                ..snail_runtime::CalibrationPolicy::default()
            });
            let report = server.run_with_runtime(&mut observer).unwrap();
            assert!(observer
                .candidate_at(TimestampNs::new(ClockDomain::Pc, 0))
                .is_none());
            (report, observer.report())
        });
        let stream = TcpStream::connect(endpoints.control).unwrap();
        let mut control = TcpControlStream::from_stream(stream, CONTROL_FRAME_LIMIT).unwrap();
        send_control(
            &mut control,
            Envelope {
                version: current_version(),
                session_id: SessionId::new(0),
                message: Message::ClientHello(ClientHello {
                    sequence: Sequence::new(0),
                    version: current_version(),
                    client_name: "calibration-observer-test",
                    capabilities: tracking_capabilities(),
                }),
            },
            Duration::from_millis(200),
            Duration::from_millis(1),
        )
        .unwrap();
        let session_id = receive_server_hello(&mut control);
        let udp = UdpSocket::bind(localhost()).unwrap();
        udp.set_read_timeout(Some(Duration::from_millis(200)))
            .unwrap();
        let t1 = TimestampNs::new(ClockDomain::Headset, 100_000_000);
        send_datagram(
            &udp,
            endpoints.realtime,
            session_id,
            Message::ClockSyncRequest(ClockSyncRequest {
                sequence: Sequence::new(0),
                t1,
            }),
        );
        let response = receive_clock_response(&udp, session_id);
        let t4_ns = t1.as_nanos() + (response.t3.as_nanos() - response.t2.as_nanos()) + 2_000_000;
        send_datagram(
            &udp,
            endpoints.realtime,
            session_id,
            Message::ClockSyncComplete(ClockSyncComplete {
                sequence: response.sequence,
                t1,
                t2: response.t2,
                t3: response.t3,
                t4: TimestampNs::new(ClockDomain::Headset, t4_ns),
            }),
        );
        thread::sleep(Duration::from_millis(5));
        let mut packet = tracking(7, t4_ns + 1_000_000, 1);
        packet.head.pose.position = [0.25, 1.5, -0.75];
        packet.head.flags = PoseFlags::POSITION_VALID
            .union(PoseFlags::ORIENTATION_VALID)
            .union(PoseFlags::POSITION_TRACKED)
            .union(PoseFlags::ORIENTATION_TRACKED)
            .union(PoseFlags::TRACKED);
        send_datagram(
            &udp,
            endpoints.realtime,
            session_id,
            Message::Tracking(packet),
        );
        thread::sleep(Duration::from_millis(30));
        send_control(
            &mut control,
            Envelope {
                version: current_version(),
                session_id,
                message: Message::Disconnect(Disconnect {
                    sequence: Sequence::new(1),
                    reason: DisconnectReason::Requested,
                }),
            },
            Duration::from_millis(200),
            Duration::from_millis(1),
        )
        .unwrap();
        let (server, observer) = server_thread.join().unwrap();
        assert_eq!(server.sessions_established, 1);
        assert_eq!(
            server
                .last_session
                .unwrap()
                .runtime_bridge
                .unwrap()
                .submitted,
            1
        );
        assert_eq!(observer.mapped_updates_observed, 1);
        assert_eq!(observer.usable_anchor_candidates, 1);
        assert_eq!(observer.rejected_candidates, 0);
        let historical = observer.last_candidate_historical.unwrap();
        assert_eq!(
            historical.head_in_quest_space.pose.position,
            packet.head.pose.position
        );
        assert_eq!(historical.pose_time_headset, packet.pose_time);
        assert_eq!(historical.pose_time_pc.domain(), ClockDomain::Pc);
        assert_eq!(historical.session_id, session_id);
    }

    fn tracking(sequence: u32, observed: u64, generation: u32) -> TrackingPacket {
        TrackingPacket {
            sequence: Sequence::new(sequence),
            observed_time: TimestampNs::new(ClockDomain::Headset, observed),
            pose_time: TimestampNs::new(ClockDomain::Headset, observed + 1_000_000),
            target_display_time: TimestampNs::new(ClockDomain::Headset, observed + 2_000_000),
            reference_space_generation: Some(generation),
            head: TrackedPose {
                pose: Pose::IDENTITY,
                flags: PoseFlags::NONE,
            },
            controllers: [None, None],
        }
    }

    fn tracking_capabilities() -> EndpointCapabilities {
        EndpointCapabilities {
            limits: Capabilities::new(1, 1, 120_000, 1).unwrap(),
            codecs: CodecSet::EMPTY,
            features: CapabilityFlags::HEAD_POSE.union(CapabilityFlags::PRIMARY_CONTROLLER_POSE),
        }
    }

    fn receive_server_hello(control: &mut TcpControlStream) -> SessionId {
        let started = Instant::now();
        loop {
            assert!(started.elapsed() < Duration::from_millis(200));
            match control.try_receive().expect("control receive succeeds") {
                ControlReceiveOutcome::Frame(frame) => {
                    let envelope = decode_message(frame).expect("server hello decodes");
                    let Message::ServerHello(hello) = envelope.message else {
                        panic!("expected server hello")
                    };
                    assert_eq!(envelope.session_id, hello.session_id);
                    return hello.session_id;
                }
                ControlReceiveOutcome::WouldBlock => thread::yield_now(),
            }
        }
    }

    fn send_datagram(
        socket: &UdpSocket,
        target: SocketAddr,
        session_id: SessionId,
        message: Message<'_>,
    ) {
        let mut bytes = [0_u8; HEADER_LEN + MAX_TRACKING_PAYLOAD_BYTES];
        let written = encode_message(
            &Envelope {
                version: current_version(),
                session_id,
                message,
            },
            &mut bytes,
        )
        .expect("test datagram encodes");
        assert_eq!(
            socket
                .send_to(&bytes[..written], target)
                .expect("test datagram sends"),
            written
        );
    }

    fn receive_clock_response(
        socket: &UdpSocket,
        session_id: SessionId,
    ) -> snail_protocol::ClockSyncResponse {
        let mut bytes = [0_u8; HEADER_LEN + MAX_TRACKING_PAYLOAD_BYTES];
        let (received, _) = socket
            .recv_from(&mut bytes)
            .expect("clock response arrives");
        let envelope = decode_message(&bytes[..received]).expect("clock response decodes");
        assert_eq!(envelope.session_id, session_id);
        let Message::ClockSyncResponse(response) = envelope.message else {
            panic!("expected clock response")
        };
        response
    }

    /// Encodes a `ClientHello` that proposes `minor`, including minors newer
    /// than this build (patched after encoding, as a future client would send).
    fn client_hello_bytes(minor: u16) -> Vec<u8> {
        let encode_minor = minor.min(current_version().minor);
        let version = ProtocolVersion::new(0, encode_minor);
        let mut bytes = [0_u8; HEADER_LEN + 512];
        let written = encode_message(
            &Envelope {
                version,
                session_id: SessionId::new(0),
                message: Message::ClientHello(ClientHello {
                    sequence: Sequence::new(0),
                    version,
                    client_name: "negotiation-test",
                    capabilities: tracking_capabilities(),
                }),
            },
            &mut bytes,
        )
        .expect("client hello encodes");
        // Envelope minor at 6..8; ClientHello proposed minor after sequence + major.
        bytes[6..8].copy_from_slice(&minor.to_le_bytes());
        bytes[HEADER_LEN + 6..HEADER_LEN + 8].copy_from_slice(&minor.to_le_bytes());
        bytes[..written].to_vec()
    }

    /// Performs one handshake proposing `minor` and returns the server's
    /// envelope version and accepted version, or `None` if it closed without a hello.
    fn negotiated_with(minor: u16) -> Option<(ProtocolVersion, ProtocolVersion)> {
        let mut config = ServerConfig::m6(localhost(), localhost(), Duration::from_millis(400));
        config.handshake_timeout = Duration::from_millis(200);
        config.peer_timeout = Duration::from_millis(150);
        let server = M6Server::bind(config).expect("localhost endpoints bind");
        let endpoints = server.endpoints();
        let server_thread = thread::spawn(move || server.run());

        let stream = TcpStream::connect(endpoints.control).expect("control connects");
        let mut control = TcpControlStream::from_stream(stream, CONTROL_FRAME_LIMIT)
            .expect("client control wraps");
        let mut outcome = control
            .try_send(&client_hello_bytes(minor))
            .expect("hello queues");
        while matches!(outcome, snail_transport::ControlSendOutcome::Pending) {
            thread::yield_now();
            outcome = control.poll_flush().expect("hello flushes");
        }
        let started = Instant::now();
        let result = loop {
            if started.elapsed() > Duration::from_millis(300) {
                break None;
            }
            match control.try_receive() {
                Ok(ControlReceiveOutcome::Frame(frame)) => {
                    let envelope = decode_message(frame).expect("server hello decodes");
                    let Message::ServerHello(hello) = envelope.message else {
                        panic!("expected server hello")
                    };
                    break Some((envelope.version, hello.accepted_version));
                }
                Ok(ControlReceiveOutcome::WouldBlock) => thread::yield_now(),
                Err(_) => break None,
            }
        };
        drop(control);
        let _ = server_thread.join().expect("server thread joins");
        result
    }

    // The largest v0.7 control message (a full `SourceList`) fits one frame.
    const _: () = assert!(
        snail_protocol::MAX_RELIABLE_MESSAGE_BYTES <= snail_transport::MAX_CONTROL_FRAME_BYTES
    );

    #[test]
    fn handshake_selects_newest_common_minor_and_encodes_hello_in_it() {
        let v = |minor| ProtocolVersion::new(0, minor);
        // Older v0.5, v0.6 and v0.7 clients: the server answers in their minor (RFC-0006).
        assert_eq!(negotiated_with(5), Some((v(5), v(5))));
        assert_eq!(negotiated_with(6), Some((v(6), v(6))));
        assert_eq!(negotiated_with(7), Some((v(7), v(7))));
        // Current client.
        let current = current_version();
        assert_eq!(negotiated_with(current.minor), Some((current, current)));
        // Future client: the server selects its own newest minor.
        assert_eq!(negotiated_with(current.minor + 1), Some((current, current)));
        // Below the negotiated window: rejected without a hello.
        assert_eq!(negotiated_with(4), None);
    }
}
