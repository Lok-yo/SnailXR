//! Bounded, lab-only UDP traffic used to create a controlled competing flow.
//!
//! This deliberately does not use the SnailXR protocol or transport facade:
//! it is an independent load source whose socket, storage, lifecycle, and
//! metrics remain distinguishable from the traffic under test.

use std::fmt;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::baseline::LabResult;
use crate::socket_diag::{SocketQueueReport, SocketQueueSampler};

const MAGIC: [u8; 4] = *b"SXCT";
const FORMAT_VERSION: u8 = 1;
const HEADER_BYTES: usize = 24;
const MIN_DATAGRAM_BYTES: usize = 64;
const MAX_DATAGRAM_BYTES: usize = 1_200;
// M6 qualification needs one uninterrupted ten-minute competing-flow window.
// Keep the lab input finite while leaving explicit startup/teardown margin.
const MAX_DURATION: Duration = Duration::from_secs(15 * 60);
const MAX_PACING: Duration = Duration::from_secs(1);
const START_TIMEOUT: Duration = Duration::from_secs(10);
const COMPLETION_SLACK: Duration = Duration::from_secs(5);
const TERMINAL_DRAIN: Duration = Duration::from_millis(50);
const CONTROL_COPY_PAUSE: Duration = Duration::from_millis(2);
const RECEIVE_POLL_PAUSE: Duration = Duration::from_micros(100);
const START_COPIES: usize = 3;
const TERMINAL_COPIES: usize = 3;
const RECENT_SEQUENCE_SLOTS: usize = 1_024;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
enum DatagramKind {
    Start = 1,
    Data = 2,
    End = 3,
}

impl DatagramKind {
    const fn from_wire(value: u8) -> Option<Self> {
        match value {
            1 => Some(Self::Start),
            2 => Some(Self::Data),
            3 => Some(Self::End),
            _ => None,
        }
    }
}

/// Explicit bounds and load parameters for one competing UDP flow.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CompetingTrafficConfig {
    /// UDP port bound by the receiving endpoint.
    pub destination_port: u16,
    /// Complete UDP payload size, including the fixed lab header.
    pub datagram_bytes: usize,
    /// Delay between data-send attempts.
    pub packet_pacing: Duration,
    /// Time for which the source attempts data sends.
    pub duration: Duration,
}

impl CompetingTrafficConfig {
    /// Creates a bounded competing-flow configuration.
    pub fn new(
        destination_port: u16,
        datagram_bytes: usize,
        pacing_microseconds: u64,
        duration_milliseconds: u64,
    ) -> LabResult<Self> {
        if destination_port == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "competing traffic destination port must be nonzero",
            )
            .into());
        }
        if !(MIN_DATAGRAM_BYTES..=MAX_DATAGRAM_BYTES).contains(&datagram_bytes) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "competing traffic datagram size must be in 64..=1200 bytes",
            )
            .into());
        }
        let packet_pacing = Duration::from_micros(pacing_microseconds);
        if packet_pacing.is_zero() || packet_pacing > MAX_PACING {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "competing traffic pacing must be in 1..=1000000 microseconds",
            )
            .into());
        }
        let duration = Duration::from_millis(duration_milliseconds);
        if duration.is_zero() || duration > MAX_DURATION {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "competing traffic duration must be in 1..=900000 milliseconds",
            )
            .into());
        }
        Ok(Self {
            destination_port,
            datagram_bytes,
            packet_pacing,
            duration,
        })
    }

    /// M4-I.2 downlink load: nominally 96 Mbit/s before scheduler overhead.
    pub fn m4i_default(destination_port: u16) -> Self {
        Self::new(destination_port, 1_200, 100, 6_000).expect("M4-I.2 traffic constants are valid")
    }

    pub(crate) const fn with_destination_port(self, destination_port: u16) -> Self {
        Self {
            destination_port,
            ..self
        }
    }

    /// Configured offered rate, excluding IP and UDP headers.
    pub fn offered_bits_per_second(self) -> u64 {
        let bits = u64::try_from(self.datagram_bytes)
            .unwrap_or(u64::MAX)
            .saturating_mul(8);
        let pacing_ns = u64::try_from(self.packet_pacing.as_nanos()).unwrap_or(u64::MAX);
        bits.saturating_mul(1_000_000_000) / pacing_ns
    }
}

/// Metrics owned by the independent traffic source.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CompetingSourceReport {
    pub attempted_data_packets: u64,
    pub admitted_data_packets: u64,
    pub admitted_data_bytes: u64,
    pub would_block: u64,
    pub start_copies_admitted: u64,
    pub terminal_copies_admitted: u64,
    pub socket_queue: SocketQueueReport,
    pub elapsed_ns: u64,
}

impl fmt::Display for CompetingSourceReport {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "attempted={} admitted={} bytes={} would_block={} start_copies={} terminal_copies={} {} elapsed_ns={}",
            self.attempted_data_packets,
            self.admitted_data_packets,
            self.admitted_data_bytes,
            self.would_block,
            self.start_copies_admitted,
            self.terminal_copies_admitted,
            self.socket_queue,
            self.elapsed_ns,
        )
    }
}

/// Metrics owned by the independent traffic sink.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CompetingSinkReport {
    pub data_packets_received: u64,
    pub unique_data_packets: u64,
    pub data_bytes_received: u64,
    pub source_admitted_packets: u64,
    pub source_to_sink_shortfall: u64,
    pub duplicate_packets: u64,
    pub reordered_packets: u64,
    pub maximum_forward_gap: u64,
    pub invalid_datagrams: u64,
    pub foreign_datagrams: u64,
    pub start_copies_received: u64,
    pub terminal_copies_received: u64,
    pub socket_queue: SocketQueueReport,
    pub elapsed_ns: u64,
}

impl fmt::Display for CompetingSinkReport {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "received={} unique={} bytes={} source_admitted={} shortfall={} duplicates={} reordered={} max_gap={} invalid={} foreign={} start_copies={} terminal_copies={} duplicate_window={} {} elapsed_ns={}",
            self.data_packets_received,
            self.unique_data_packets,
            self.data_bytes_received,
            self.source_admitted_packets,
            self.source_to_sink_shortfall,
            self.duplicate_packets,
            self.reordered_packets,
            self.maximum_forward_gap,
            self.invalid_datagrams,
            self.foreign_datagrams,
            self.start_copies_received,
            self.terminal_copies_received,
            RECENT_SEQUENCE_SLOTS,
            self.socket_queue,
            self.elapsed_ns,
        )
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Header {
    kind: DatagramKind,
    run_id: u64,
    value: u64,
}

/// Binds the second, receiver-owned UDP socket before session establishment.
pub fn bind_sink(server_address: SocketAddr, destination_port: u16) -> LabResult<UdpSocket> {
    let bind_address = match server_address {
        SocketAddr::V4(_) => SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), destination_port),
        SocketAddr::V6(_) => SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), destination_port),
    };
    let socket = UdpSocket::bind(bind_address)?;
    socket.set_nonblocking(true)?;
    Ok(socket)
}

/// Sends a paced flow using one socket and one reused fixed-size buffer.
pub fn run_source(
    target: SocketAddr,
    config: CompetingTrafficConfig,
) -> LabResult<CompetingSourceReport> {
    let bind_address = match target {
        SocketAddr::V4(_) => SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0),
        SocketAddr::V6(_) => SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 0),
    };
    let socket = UdpSocket::bind(bind_address)?;
    socket.set_nonblocking(true)?;
    let mut socket_queue = SocketQueueSampler::new(&socket);
    let run_id = make_run_id(socket.local_addr()?);
    let mut buffer = [0_u8; MAX_DATAGRAM_BYTES];
    fill_payload(&mut buffer[..config.datagram_bytes]);

    let start_copies_admitted = send_control_copies(
        &socket,
        target,
        &mut buffer[..config.datagram_bytes],
        Header {
            kind: DatagramKind::Start,
            run_id,
            value: config_fingerprint(config),
        },
        START_COPIES,
    )?;
    if start_copies_admitted == 0 {
        return Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            "competing traffic START was not admitted",
        )
        .into());
    }

    let started = Instant::now();
    let mut attempted_data_packets = 0_u64;
    let mut admitted_data_packets = 0_u64;
    let mut admitted_data_bytes = 0_u64;
    let mut would_block = 0_u64;
    while started.elapsed() < config.duration {
        write_header(
            &mut buffer,
            Header {
                kind: DatagramKind::Data,
                run_id,
                value: admitted_data_packets,
            },
        );
        attempted_data_packets = attempted_data_packets.saturating_add(1);
        match socket.send_to(&buffer[..config.datagram_bytes], target) {
            Ok(bytes) if bytes == config.datagram_bytes => {
                admitted_data_packets = admitted_data_packets.saturating_add(1);
                admitted_data_bytes =
                    admitted_data_bytes.saturating_add(u64::try_from(bytes).unwrap_or(u64::MAX));
            }
            Ok(bytes) => {
                return Err(io::Error::other(format!(
                    "partial competing UDP datagram: sent {bytes}, expected {}",
                    config.datagram_bytes
                ))
                .into())
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                would_block = would_block.saturating_add(1);
            }
            Err(error) => return Err(error.into()),
        }
        if attempted_data_packets.is_multiple_of(4_096) {
            socket_queue.sample();
        }
        thread::sleep(config.packet_pacing);
    }

    let terminal_copies_admitted = send_control_copies(
        &socket,
        target,
        &mut buffer[..config.datagram_bytes],
        Header {
            kind: DatagramKind::End,
            run_id,
            value: admitted_data_packets,
        },
        TERMINAL_COPIES,
    )?;
    if terminal_copies_admitted == 0 {
        return Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            "competing traffic END was not admitted",
        )
        .into());
    }

    Ok(CompetingSourceReport {
        attempted_data_packets,
        admitted_data_packets,
        admitted_data_bytes,
        would_block,
        start_copies_admitted,
        terminal_copies_admitted,
        socket_queue: socket_queue.finish(),
        elapsed_ns: elapsed_ns(started),
    })
}

/// Receives one explicitly delimited flow into one reused fixed-size buffer.
pub fn run_sink(
    socket: UdpSocket,
    expected_source_ip: IpAddr,
    config: CompetingTrafficConfig,
) -> LabResult<CompetingSinkReport> {
    let waiting_started = Instant::now();
    let mut socket_queue = SocketQueueSampler::new(&socket);
    let mut buffer = [0_u8; MAX_DATAGRAM_BYTES + 1];
    let mut active_started = None;
    let mut terminal_seen_at = None;
    let mut peer = None;
    let mut run_id = None;
    let mut recent_sequences = [u64::MAX; RECENT_SEQUENCE_SLOTS];
    let mut data_packets_received = 0_u64;
    let mut unique_data_packets = 0_u64;
    let mut data_bytes_received = 0_u64;
    let mut source_admitted_packets = None;
    let mut duplicate_packets = 0_u64;
    let mut reordered_packets = 0_u64;
    let mut maximum_forward_gap = 0_u64;
    let mut invalid_datagrams = 0_u64;
    let mut foreign_datagrams = 0_u64;
    let mut start_copies_received = 0_u64;
    let mut terminal_copies_received = 0_u64;
    let mut highest_sequence = None;

    loop {
        if active_started.is_none() && waiting_started.elapsed() >= START_TIMEOUT {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "competing traffic START timed out",
            )
            .into());
        }
        if terminal_seen_at.is_none()
            && active_started.is_some_and(|started: Instant| {
                started.elapsed()
                    >= config
                        .duration
                        .checked_add(COMPLETION_SLACK)
                        .unwrap_or(Duration::MAX)
            })
        {
            return Err(
                io::Error::new(io::ErrorKind::TimedOut, "competing traffic END timed out").into(),
            );
        }
        if terminal_seen_at.is_some_and(|seen: Instant| seen.elapsed() >= TERMINAL_DRAIN) {
            break;
        }

        let (bytes, source) = match socket.recv_from(&mut buffer) {
            Ok(received) => received,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(RECEIVE_POLL_PAUSE);
                continue;
            }
            Err(error) => return Err(error.into()),
        };
        if source.ip() != expected_source_ip {
            foreign_datagrams = foreign_datagrams.saturating_add(1);
            continue;
        }
        if bytes != config.datagram_bytes || !payload_is_valid(&buffer[..bytes]) {
            invalid_datagrams = invalid_datagrams.saturating_add(1);
            continue;
        }
        let Some(header) = read_header(&buffer[..bytes]) else {
            invalid_datagrams = invalid_datagrams.saturating_add(1);
            continue;
        };

        match (run_id, peer, header.kind) {
            (None, None, DatagramKind::Start) if header.value == config_fingerprint(config) => {
                run_id = Some(header.run_id);
                peer = Some(source);
                active_started = Some(Instant::now());
                start_copies_received = start_copies_received.saturating_add(1);
            }
            (Some(expected_run), Some(expected_peer), _)
                if header.run_id != expected_run || source != expected_peer =>
            {
                foreign_datagrams = foreign_datagrams.saturating_add(1);
            }
            (Some(_), Some(_), DatagramKind::Start) => {
                start_copies_received = start_copies_received.saturating_add(1);
            }
            (Some(_), Some(_), DatagramKind::Data) => {
                data_packets_received = data_packets_received.saturating_add(1);
                data_bytes_received =
                    data_bytes_received.saturating_add(u64::try_from(bytes).unwrap_or(u64::MAX));
                if data_packets_received.is_multiple_of(4_096) {
                    socket_queue.sample();
                }
                let slot = usize::try_from(
                    header.value % u64::try_from(RECENT_SEQUENCE_SLOTS).unwrap_or(u64::MAX),
                )
                .unwrap_or(0);
                if recent_sequences[slot] == header.value {
                    duplicate_packets = duplicate_packets.saturating_add(1);
                    continue;
                }
                recent_sequences[slot] = header.value;
                unique_data_packets = unique_data_packets.saturating_add(1);
                match highest_sequence {
                    None => {
                        maximum_forward_gap = maximum_forward_gap.max(header.value);
                        highest_sequence = Some(header.value);
                    }
                    Some(highest) if header.value > highest => {
                        maximum_forward_gap = maximum_forward_gap
                            .max(header.value.saturating_sub(highest).saturating_sub(1));
                        highest_sequence = Some(header.value);
                    }
                    Some(_) => reordered_packets = reordered_packets.saturating_add(1),
                }
            }
            (Some(_), Some(_), DatagramKind::End) => {
                if source_admitted_packets.is_some_and(|value| value != header.value) {
                    return Err(io::Error::other(
                        "competing traffic END counters were inconsistent",
                    )
                    .into());
                }
                source_admitted_packets = Some(header.value);
                terminal_copies_received = terminal_copies_received.saturating_add(1);
                terminal_seen_at.get_or_insert_with(Instant::now);
            }
            _ => invalid_datagrams = invalid_datagrams.saturating_add(1),
        }
    }

    let source_admitted_packets = source_admitted_packets
        .ok_or_else(|| io::Error::other("competing traffic completed without END counter"))?;
    Ok(CompetingSinkReport {
        data_packets_received,
        unique_data_packets,
        data_bytes_received,
        source_admitted_packets,
        source_to_sink_shortfall: source_admitted_packets.saturating_sub(unique_data_packets),
        duplicate_packets,
        reordered_packets,
        maximum_forward_gap,
        invalid_datagrams,
        foreign_datagrams,
        start_copies_received,
        terminal_copies_received,
        socket_queue: socket_queue.finish(),
        elapsed_ns: elapsed_ns(
            active_started.ok_or_else(|| io::Error::other("competing traffic never started"))?,
        ),
    })
}

fn send_control_copies(
    socket: &UdpSocket,
    target: SocketAddr,
    buffer: &mut [u8],
    header: Header,
    copies: usize,
) -> LabResult<u64> {
    write_header(buffer, header);
    let mut admitted = 0_u64;
    for _ in 0..copies {
        match socket.send_to(buffer, target) {
            Ok(bytes) if bytes == buffer.len() => admitted = admitted.saturating_add(1),
            Ok(bytes) => {
                return Err(io::Error::other(format!(
                    "partial competing UDP control datagram: sent {bytes}, expected {}",
                    buffer.len()
                ))
                .into())
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
            Err(error) => return Err(error.into()),
        }
        thread::sleep(CONTROL_COPY_PAUSE);
    }
    Ok(admitted)
}

fn fill_payload(buffer: &mut [u8]) {
    for (index, byte) in buffer.iter_mut().enumerate().skip(HEADER_BYTES) {
        *byte = 0xa5 ^ u8::try_from(index % 251).unwrap_or(0);
    }
}

fn payload_is_valid(buffer: &[u8]) -> bool {
    buffer
        .iter()
        .enumerate()
        .skip(HEADER_BYTES)
        .all(|(index, byte)| *byte == (0xa5 ^ u8::try_from(index % 251).unwrap_or(0)))
}

fn write_header(buffer: &mut [u8], header: Header) {
    buffer[..4].copy_from_slice(&MAGIC);
    buffer[4] = FORMAT_VERSION;
    buffer[5] = header.kind as u8;
    buffer[6..8].fill(0);
    buffer[8..16].copy_from_slice(&header.run_id.to_be_bytes());
    buffer[16..24].copy_from_slice(&header.value.to_be_bytes());
}

fn read_header(buffer: &[u8]) -> Option<Header> {
    if buffer.len() < HEADER_BYTES || buffer[..4] != MAGIC || buffer[4] != FORMAT_VERSION {
        return None;
    }
    let kind = DatagramKind::from_wire(buffer[5])?;
    let run_id = u64::from_be_bytes(buffer[8..16].try_into().ok()?);
    let value = u64::from_be_bytes(buffer[16..24].try_into().ok()?);
    Some(Header {
        kind,
        run_id,
        value,
    })
}

fn make_run_id(local_address: SocketAddr) -> u64 {
    let time = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    u64::try_from(time.as_nanos())
        .unwrap_or(u64::MAX)
        .rotate_left(17)
        ^ u64::from(local_address.port())
}

fn config_fingerprint(config: CompetingTrafficConfig) -> u64 {
    let datagram_bytes = u64::try_from(config.datagram_bytes).unwrap_or(u64::MAX);
    let pacing_microseconds = u64::try_from(config.packet_pacing.as_micros()).unwrap_or(u64::MAX);
    let duration_milliseconds = u64::try_from(config.duration.as_millis()).unwrap_or(u64::MAX);
    datagram_bytes.rotate_left(41)
        ^ pacing_microseconds.rotate_left(19)
        ^ duration_milliseconds
        ^ 0x534e_4149_4c58_5232
}

fn elapsed_ns(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};
    use std::thread;

    use super::{
        bind_sink, run_sink, run_source, CompetingTrafficConfig, MAX_DATAGRAM_BYTES,
        MIN_DATAGRAM_BYTES,
    };

    #[test]
    fn configuration_enforces_all_resource_bounds() {
        assert!(CompetingTrafficConfig::new(1, MIN_DATAGRAM_BYTES, 1, 1).is_ok());
        assert!(
            CompetingTrafficConfig::new(65_535, MAX_DATAGRAM_BYTES, 1_000_000, 900_000).is_ok()
        );
        assert!(CompetingTrafficConfig::new(0, 1_200, 100, 100).is_err());
        assert!(CompetingTrafficConfig::new(1, MIN_DATAGRAM_BYTES - 1, 100, 100).is_err());
        assert!(CompetingTrafficConfig::new(1, MAX_DATAGRAM_BYTES + 1, 100, 100).is_err());
        assert!(CompetingTrafficConfig::new(1, 1_200, 0, 100).is_err());
        assert!(CompetingTrafficConfig::new(1, 1_200, 1_000_001, 100).is_err());
        assert!(CompetingTrafficConfig::new(1, 1_200, 100, 0).is_err());
        assert!(CompetingTrafficConfig::new(1, 1_200, 100, 900_001).is_err());
    }

    #[test]
    fn localhost_flow_has_explicit_start_and_terminal_accounting() {
        let loopback = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0);
        let sink = bind_sink(loopback, 0).expect("ephemeral localhost sink must bind");
        let sink_address = sink.local_addr().expect("sink address is available");
        let config = CompetingTrafficConfig::new(sink_address.port(), 256, 500, 25)
            .expect("test traffic constants are valid");
        let receiver =
            thread::spawn(move || run_sink(sink, IpAddr::V4(Ipv4Addr::LOCALHOST), config));
        let source = run_source(sink_address, config).expect("localhost source must complete");
        let sink = receiver
            .join()
            .expect("localhost sink thread must not panic")
            .expect("localhost sink must complete");

        assert!(source.admitted_data_packets > 0);
        assert_eq!(sink.source_admitted_packets, source.admitted_data_packets);
        assert!(sink.unique_data_packets <= source.admitted_data_packets);
        assert!(sink.start_copies_received > 0);
        assert!(sink.terminal_copies_received > 0);
        assert_eq!(sink.invalid_datagrams, 0);
    }
}
