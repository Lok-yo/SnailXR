//! Bounded reliable-control framing over nonblocking TCP.

use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::Duration;

use crate::{Channel, TransportError, TransportMetrics};

/// Compile-time ceiling for one reliable control frame.
pub const MAX_CONTROL_FRAME_BYTES: usize = 4_096;
const LENGTH_PREFIX_BYTES: usize = 2;

/// Result of attempting or polling one bounded control send.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ControlSendOutcome {
    /// The entire length-prefixed frame reached the TCP socket API.
    Sent,
    /// A partial frame remains in the stream's single bounded pending slot.
    Pending,
}

/// Result of polling the reliable control receive stream.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ControlReceiveOutcome<'a> {
    /// One complete transport frame, without its outer length prefix.
    Frame(&'a [u8]),
    /// No complete frame is available yet.
    WouldBlock,
}

/// Nonblocking TCP control stream with exactly one bounded TX and RX frame.
///
/// The two-byte little-endian outer length permits framing without parsing the
/// SnailXR protocol. A second send is rejected while a partial first send is
/// pending. No unbounded retry or message queue exists inside this type.
#[derive(Debug)]
pub struct TcpControlStream {
    stream: TcpStream,
    maximum_frame_bytes: usize,
    write_buffer: [u8; MAX_CONTROL_FRAME_BYTES + LENGTH_PREFIX_BYTES],
    write_length: usize,
    write_position: usize,
    read_prefix: [u8; LENGTH_PREFIX_BYTES],
    read_prefix_position: usize,
    read_buffer: [u8; MAX_CONTROL_FRAME_BYTES],
    read_expected: Option<usize>,
    read_position: usize,
    metrics: TransportMetrics,
}

impl TcpControlStream {
    /// Connects and configures a low-latency nonblocking control stream.
    pub fn connect(
        address: SocketAddr,
        maximum_frame_bytes: usize,
    ) -> Result<Self, TransportError> {
        let stream = TcpStream::connect(address)?;
        Self::from_stream(stream, maximum_frame_bytes)
    }

    /// Connects with an explicit finite establishment timeout, then switches
    /// to the same bounded nonblocking control behavior as [`Self::connect`].
    pub fn connect_timeout(
        address: SocketAddr,
        maximum_frame_bytes: usize,
        timeout: Duration,
    ) -> Result<Self, TransportError> {
        if timeout.is_zero() {
            return Err(TransportError::InvalidConfiguration(
                "control_connect_timeout",
            ));
        }
        let stream = TcpStream::connect_timeout(&address, timeout)?;
        Self::from_stream(stream, maximum_frame_bytes)
    }

    /// Wraps an accepted or connected TCP stream.
    pub fn from_stream(
        stream: TcpStream,
        maximum_frame_bytes: usize,
    ) -> Result<Self, TransportError> {
        if maximum_frame_bytes == 0
            || maximum_frame_bytes > MAX_CONTROL_FRAME_BYTES
            || maximum_frame_bytes > usize::from(u16::MAX)
        {
            return Err(TransportError::InvalidConfiguration(
                "maximum_control_frame_bytes",
            ));
        }
        stream.set_nodelay(true)?;
        stream.set_nonblocking(true)?;
        Ok(Self {
            stream,
            maximum_frame_bytes,
            write_buffer: [0; MAX_CONTROL_FRAME_BYTES + LENGTH_PREFIX_BYTES],
            write_length: 0,
            write_position: 0,
            read_prefix: [0; LENGTH_PREFIX_BYTES],
            read_prefix_position: 0,
            read_buffer: [0; MAX_CONTROL_FRAME_BYTES],
            read_expected: None,
            read_position: 0,
            metrics: TransportMetrics::default(),
        })
    }

    /// Copies one frame into the only pending slot and tries to flush it.
    pub fn try_send(&mut self, frame: &[u8]) -> Result<ControlSendOutcome, TransportError> {
        if self.write_length != 0 {
            self.metrics.record_queue_rejection(Channel::Control);
            return Err(TransportError::ControlBackpressured);
        }
        if frame.is_empty() {
            return Err(TransportError::EmptyPacket);
        }
        if frame.len() > self.maximum_frame_bytes {
            self.metrics.oversized_packets = self.metrics.oversized_packets.saturating_add(1);
            return Err(TransportError::PacketTooLarge {
                actual: frame.len(),
                maximum: self.maximum_frame_bytes,
            });
        }

        let length = u16::try_from(frame.len()).expect("validated control length fits in u16");
        self.write_buffer[..LENGTH_PREFIX_BYTES].copy_from_slice(&length.to_le_bytes());
        self.write_buffer[LENGTH_PREFIX_BYTES..LENGTH_PREFIX_BYTES + frame.len()]
            .copy_from_slice(frame);
        self.write_length = LENGTH_PREFIX_BYTES + frame.len();
        self.write_position = 0;
        self.poll_flush()
    }

    /// Continues a previously partial send without admitting another frame.
    pub fn poll_flush(&mut self) -> Result<ControlSendOutcome, TransportError> {
        while self.write_position < self.write_length {
            match self
                .stream
                .write(&self.write_buffer[self.write_position..self.write_length])
            {
                Ok(0) => return Err(TransportError::ConnectionClosed),
                Ok(written) => self.write_position += written,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    self.metrics.record_would_block(Channel::Control);
                    return Ok(ControlSendOutcome::Pending);
                }
                Err(error) => return Err(TransportError::Io(error)),
            }
        }

        if self.write_length != 0 {
            let payload_bytes = self.write_length - LENGTH_PREFIX_BYTES;
            self.metrics.record_sent(Channel::Control, payload_bytes);
            self.write_length = 0;
            self.write_position = 0;
        }
        Ok(ControlSendOutcome::Sent)
    }

    /// Polls until one complete bounded frame or the first would-block boundary.
    pub fn try_receive(&mut self) -> Result<ControlReceiveOutcome<'_>, TransportError> {
        loop {
            if self.read_expected.is_none() {
                match self
                    .stream
                    .read(&mut self.read_prefix[self.read_prefix_position..])
                {
                    Ok(0) => return Err(TransportError::ConnectionClosed),
                    Ok(read) => self.read_prefix_position += read,
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                        return Ok(ControlReceiveOutcome::WouldBlock);
                    }
                    Err(error) => return Err(TransportError::Io(error)),
                }
                if self.read_prefix_position != LENGTH_PREFIX_BYTES {
                    continue;
                }
                let expected = usize::from(u16::from_le_bytes(self.read_prefix));
                if expected == 0 || expected > self.maximum_frame_bytes {
                    return Err(TransportError::PacketTooLarge {
                        actual: expected,
                        maximum: self.maximum_frame_bytes,
                    });
                }
                self.read_expected = Some(expected);
                self.read_position = 0;
            }

            let expected = self
                .read_expected
                .expect("read_expected was established above");
            match self
                .stream
                .read(&mut self.read_buffer[self.read_position..expected])
            {
                Ok(0) => return Err(TransportError::ConnectionClosed),
                Ok(read) => self.read_position += read,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    return Ok(ControlReceiveOutcome::WouldBlock);
                }
                Err(error) => return Err(TransportError::Io(error)),
            }
            if self.read_position == expected {
                self.read_expected = None;
                self.read_prefix_position = 0;
                self.read_position = 0;
                self.metrics.record_received(Channel::Control, expected);
                return Ok(ControlReceiveOutcome::Frame(&self.read_buffer[..expected]));
            }
        }
    }

    /// Whether a partially written control frame occupies the pending slot.
    pub const fn has_pending_send(&self) -> bool {
        self.write_length != 0
    }

    /// Configured control-frame limit, excluding the outer length prefix.
    pub const fn maximum_frame_bytes(&self) -> usize {
        self.maximum_frame_bytes
    }

    /// Returns an immutable producer-owned metrics snapshot.
    pub const fn metrics(&self) -> TransportMetrics {
        self.metrics
    }
}

#[cfg(test)]
mod tests {
    use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, TcpStream};
    use std::time::Duration;

    use crate::TransportError;

    use super::{ControlReceiveOutcome, ControlSendOutcome, TcpControlStream};

    #[test]
    fn localhost_control_frame_round_trip_is_length_delimited() {
        let listener = TcpListener::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0))
            .expect("localhost TCP listener must bind");
        let address = listener
            .local_addr()
            .expect("listener address is available");
        let client_stream = TcpStream::connect(address).expect("localhost TCP must connect");
        let (server_stream, _) = listener.accept().expect("localhost TCP must accept");
        let mut client =
            TcpControlStream::from_stream(client_stream, 64).expect("client stream is valid");
        let mut server =
            TcpControlStream::from_stream(server_stream, 64).expect("server stream is valid");

        let send = client.try_send(b"hello").expect("control send must start");
        if send == ControlSendOutcome::Pending {
            while client.poll_flush().expect("pending send must flush")
                == ControlSendOutcome::Pending
            {
                std::thread::yield_now();
            }
        }

        let frame = loop {
            match server.try_receive().expect("control receive must not fail") {
                ControlReceiveOutcome::Frame(frame) => break frame.to_vec(),
                ControlReceiveOutcome::WouldBlock => std::thread::yield_now(),
            }
        };
        assert_eq!(frame, b"hello");
        assert_eq!(
            client
                .metrics()
                .channel(crate::Channel::Control)
                .sent_packets,
            1
        );
        assert_eq!(
            server
                .metrics()
                .channel(crate::Channel::Control)
                .received_packets,
            1
        );
    }

    #[test]
    fn connect_timeout_must_be_explicitly_nonzero() {
        assert!(matches!(
            TcpControlStream::connect_timeout(localhost(), 64, Duration::ZERO),
            Err(TransportError::InvalidConfiguration(
                "control_connect_timeout"
            ))
        ));
    }

    fn localhost() -> SocketAddr {
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)
    }
}
