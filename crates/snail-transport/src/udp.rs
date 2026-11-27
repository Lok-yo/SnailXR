//! Nonblocking UDP baseline with no hidden application queue.

use std::io;
use std::net::{SocketAddr, UdpSocket};

use snail_core::TimestampNs;

use crate::{RealtimePacket, ReceiveOutcome, SendOutcome, TransportError, TransportMetrics};

/// Maximum UDP payload representable on IPv4.
pub const MAX_UDP_DATAGRAM_BYTES: usize = 65_507;

/// IPv4 TOS byte for latency-critical uplink state (tracking, clock sync).
///
/// DSCP 46 (EF). Linux mac80211 maps it to 802.11 UP 5 (`AC_VI`) by
/// precedence, and RFC 8325 QoS maps used by modern APs map it to UP 6
/// (`AC_VO`). Either way it leaves best-effort WMM contention.
pub const TOS_REALTIME_EF: u8 = 0xB8;

/// IPv4 TOS byte for interactive video. DSCP 34 (AF41) maps to UP 4
/// (`AC_VI`) under both the legacy precedence mapping and RFC 8325.
pub const TOS_INTERACTIVE_VIDEO_AF41: u8 = 0x88;

/// Optional kernel socket tuning for a realtime UDP endpoint.
///
/// Every field is advisory: the kernel may clamp buffer sizes (Linux caps
/// them at `net.core.{w,r}mem_max`) and some platforms ignore TOS. Callers
/// should log the returned [`AppliedSocketTuning`] instead of assuming.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct SocketTuning {
    /// Requested `SO_SNDBUF` in bytes.
    pub send_buffer_bytes: Option<usize>,
    /// Requested `SO_RCVBUF` in bytes.
    pub receive_buffer_bytes: Option<usize>,
    /// Requested IPv4 TOS / IPv6 traffic class byte.
    pub tos: Option<u8>,
}

impl SocketTuning {
    /// Server side of a PCVR stream: deep send queue for keyframe bursts,
    /// moderate receive queue for tracking, AF41 video marking.
    pub const fn pcvr_server() -> Self {
        Self {
            send_buffer_bytes: Some(4 * 1024 * 1024),
            receive_buffer_bytes: Some(2 * 1024 * 1024),
            tos: Some(TOS_INTERACTIVE_VIDEO_AF41),
        }
    }

    /// Headset side of a PCVR stream: deep receive queue so a keyframe burst
    /// survives a late network-thread wakeup, EF marking for tracking uplink.
    pub const fn pcvr_headset() -> Self {
        Self {
            send_buffer_bytes: Some(256 * 1024),
            receive_buffer_bytes: Some(4 * 1024 * 1024),
            tos: Some(TOS_REALTIME_EF),
        }
    }
}

/// Kernel-reported result of [`UdpTransport::apply_tuning`].
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct AppliedSocketTuning {
    /// Effective `SO_SNDBUF` as reported by the kernel.
    pub send_buffer_bytes: Option<usize>,
    /// Effective `SO_RCVBUF` as reported by the kernel.
    pub receive_buffer_bytes: Option<usize>,
    /// Whether the TOS/traffic-class request was accepted.
    pub tos_applied: bool,
}

/// A nonblocking datagram socket whose send call never retains caller bytes.
#[derive(Debug)]
pub struct UdpTransport {
    socket: UdpSocket,
    maximum_datagram_bytes: usize,
    metrics: TransportMetrics,
}

impl UdpTransport {
    /// Binds a nonblocking UDP socket with an explicit datagram bound.
    pub fn bind(
        local_address: SocketAddr,
        maximum_datagram_bytes: usize,
    ) -> Result<Self, TransportError> {
        if maximum_datagram_bytes == 0 || maximum_datagram_bytes > MAX_UDP_DATAGRAM_BYTES {
            return Err(TransportError::InvalidConfiguration(
                "maximum_datagram_bytes",
            ));
        }
        let socket = UdpSocket::bind(local_address)?;
        socket.set_nonblocking(true)?;
        Ok(Self {
            socket,
            maximum_datagram_bytes,
            metrics: TransportMetrics::default(),
        })
    }

    /// Returns the operating-system-selected local endpoint.
    pub fn local_address(&self) -> Result<SocketAddr, TransportError> {
        Ok(self.socket.local_addr()?)
    }

    /// Attempts one complete datagram send without retaining `packet.bytes`.
    pub fn try_send_to(
        &mut self,
        packet: RealtimePacket<'_>,
        target: SocketAddr,
        now: TimestampNs,
    ) -> Result<SendOutcome, TransportError> {
        if packet.bytes.is_empty() {
            return Err(TransportError::EmptyPacket);
        }
        if packet.bytes.len() > self.maximum_datagram_bytes {
            self.metrics.oversized_packets = self.metrics.oversized_packets.saturating_add(1);
            return Err(TransportError::PacketTooLarge {
                actual: packet.bytes.len(),
                maximum: self.maximum_datagram_bytes,
            });
        }
        if let Some(deadline) = packet.deadline {
            if deadline.domain() != now.domain() {
                return Err(TransportError::ClockDomainMismatch);
            }
            if now > deadline {
                self.metrics.record_expired(packet.channel);
                return Ok(SendOutcome::DroppedExpired);
            }
        }

        match self.socket.send_to(packet.bytes, target) {
            Ok(sent) if sent == packet.bytes.len() => {
                self.metrics.record_sent(packet.channel, sent);
                Ok(SendOutcome::Sent { bytes: sent })
            }
            Ok(sent) => Err(TransportError::PartialDatagram {
                sent,
                expected: packet.bytes.len(),
            }),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                self.metrics.record_would_block(packet.channel);
                Ok(SendOutcome::WouldBlock)
            }
            Err(error) => Err(TransportError::Io(error)),
        }
    }

    /// Attempts to receive one complete datagram into caller-owned storage.
    ///
    /// The buffer must cover the configured datagram maximum so truncation
    /// cannot be silently interpreted as a valid protocol message.
    pub fn try_receive_from(
        &mut self,
        output: &mut [u8],
    ) -> Result<ReceiveOutcome, TransportError> {
        if output.len() < self.maximum_datagram_bytes {
            return Err(TransportError::ReceiveBufferTooSmall {
                actual: output.len(),
                required: self.maximum_datagram_bytes,
            });
        }
        match self.socket.recv_from(output) {
            Ok((bytes, peer)) => {
                self.metrics.raw_received_datagrams =
                    self.metrics.raw_received_datagrams.saturating_add(1);
                self.metrics.raw_received_bytes = self
                    .metrics
                    .raw_received_bytes
                    .saturating_add(u64::try_from(bytes).unwrap_or(u64::MAX));
                Ok(ReceiveOutcome::Received { bytes, peer })
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                Ok(ReceiveOutcome::WouldBlock)
            }
            Err(error) => Err(TransportError::Io(error)),
        }
    }

    /// Records the protocol classification of one received datagram.
    pub fn record_received(&mut self, channel: crate::Channel, bytes: usize) {
        self.metrics.record_received(channel, bytes);
    }

    /// Records a datagram rejected by session or protocol validation.
    pub fn record_invalid(&mut self) {
        self.metrics.record_invalid_datagram();
    }

    /// Records a duplicate channel sequence detected by the application.
    pub fn record_duplicate(&mut self, channel: crate::Channel) {
        self.metrics.record_duplicate(channel);
    }

    /// Records an older/reordered channel sequence detected by the application.
    pub fn record_reordered(&mut self, channel: crate::Channel) {
        self.metrics.record_reordered(channel);
    }

    /// Records replacement of one stale latest-state value.
    pub fn record_replaced(&mut self, channel: crate::Channel) {
        self.metrics.record_replaced(channel);
    }

    /// Returns an immutable producer-owned metrics snapshot.
    pub const fn metrics(&self) -> TransportMetrics {
        self.metrics
    }

    /// Configured datagram ceiling.
    pub const fn maximum_datagram_bytes(&self) -> usize {
        self.maximum_datagram_bytes
    }

    /// Applies best-effort buffer and QoS tuning, returning effective values.
    ///
    /// Individual option failures are not fatal: an unprivileged process or
    /// a restricted platform must still be able to stream untuned.
    pub fn apply_tuning(&self, tuning: SocketTuning) -> AppliedSocketTuning {
        let socket = socket2::SockRef::from(&self.socket);
        if let Some(bytes) = tuning.send_buffer_bytes {
            let _ = socket.set_send_buffer_size(bytes);
        }
        if let Some(bytes) = tuning.receive_buffer_bytes {
            let _ = socket.set_recv_buffer_size(bytes);
        }
        let tos_applied = tuning
            .tos
            .is_some_and(|tos| match self.socket.local_addr() {
                Ok(SocketAddr::V4(_)) => socket.set_tos(u32::from(tos)).is_ok(),
                Ok(SocketAddr::V6(_)) => socket.set_tclass_v6(u32::from(tos)).is_ok(),
                Err(_) => false,
            });
        AppliedSocketTuning {
            send_buffer_bytes: socket.send_buffer_size().ok(),
            receive_buffer_bytes: socket.recv_buffer_size().ok(),
            tos_applied,
        }
    }

    /// Requests larger OS UDP send/receive socket buffers and returns the actual
    /// kernel-configured capacities (since Linux caps and doubles values).
    pub fn configure_socket_buffers(
        &self,
        send_bytes: Option<usize>,
        recv_bytes: Option<usize>,
    ) -> (Option<usize>, Option<usize>) {
        let applied = self.apply_tuning(SocketTuning {
            send_buffer_bytes: send_bytes,
            receive_buffer_bytes: recv_bytes,
            tos: None,
        });
        (applied.send_buffer_bytes, applied.receive_buffer_bytes)
    }

    /// Waits up to `timeout` for at least one UDP datagram to become readable.
    pub fn poll_readable(&self, timeout: std::time::Duration) -> bool {
        socket_opts::poll_readable(&self.socket, timeout)
    }
}

#[cfg(unix)]
#[allow(unsafe_code)]
mod socket_opts {
    use std::net::UdpSocket;
    use std::os::fd::AsRawFd;
    use std::time::Duration;

    pub fn poll_readable(socket: &UdpSocket, timeout: Duration) -> bool {
        let timeout_ms = if timeout.is_zero() {
            0
        } else {
            i32::try_from(timeout.as_millis())
                .unwrap_or(i32::MAX)
                .max(1)
        };
        let mut pfd = libc::pollfd {
            fd: socket.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: `pfd` references a valid descriptor owned by `socket`.
        let rc = unsafe { libc::poll(&raw mut pfd, 1, timeout_ms) };
        rc > 0 && (pfd.revents & (libc::POLLIN | libc::POLLERR | libc::POLLHUP)) != 0
    }
}

#[cfg(not(unix))]
mod socket_opts {
    use std::net::UdpSocket;
    use std::time::Duration;

    pub fn poll_readable(_socket: &UdpSocket, timeout: Duration) -> bool {
        if !timeout.is_zero() {
            std::thread::sleep(timeout);
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};

    use snail_core::{ClockDomain, SessionId, TimestampNs};

    use crate::{Channel, RealtimePacket, ReceiveOutcome, SendOutcome, TransportError};

    use super::UdpTransport;

    fn localhost() -> SocketAddr {
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)
    }

    fn packet<'a>(bytes: &'a [u8]) -> RealtimePacket<'a> {
        RealtimePacket {
            channel: Channel::Tracking,
            session_id: SessionId::new(1),
            sequence: 7,
            frame_id: None,
            deadline: None,
            bytes,
        }
    }

    #[test]
    fn localhost_datagram_round_trip_uses_caller_buffers() {
        let mut sender = UdpTransport::bind(localhost(), 64).expect("localhost UDP must bind");
        let mut receiver = UdpTransport::bind(localhost(), 64).expect("localhost UDP must bind");
        let destination = receiver
            .local_address()
            .expect("bound address is available");

        assert_eq!(
            sender
                .try_send_to(
                    packet(b"tracking"),
                    destination,
                    TimestampNs::new(ClockDomain::Pc, 1),
                )
                .expect("localhost send must not fail"),
            SendOutcome::Sent { bytes: 8 }
        );

        let mut output = [0_u8; 64];
        let received = loop {
            match receiver
                .try_receive_from(&mut output)
                .expect("localhost receive must not fail")
            {
                ReceiveOutcome::Received { bytes, .. } => break bytes,
                ReceiveOutcome::WouldBlock => std::thread::yield_now(),
            }
        };
        assert_eq!(&output[..received], b"tracking");
        receiver.record_received(Channel::Tracking, received);
        assert_eq!(
            receiver
                .metrics()
                .channel(Channel::Tracking)
                .received_packets,
            1
        );
    }

    #[test]
    fn expiration_and_size_are_checked_before_socket_admission() {
        let mut transport = UdpTransport::bind(localhost(), 4).expect("localhost UDP must bind");
        let destination = transport
            .local_address()
            .expect("bound address is available");
        let mut expired = packet(b"1234");
        expired.deadline = Some(TimestampNs::new(ClockDomain::Pc, 9));
        assert_eq!(
            transport
                .try_send_to(expired, destination, TimestampNs::new(ClockDomain::Pc, 10),)
                .expect("expiration is an outcome"),
            SendOutcome::DroppedExpired
        );
        assert!(matches!(
            transport.try_send_to(
                packet(b"12345"),
                destination,
                TimestampNs::new(ClockDomain::Pc, 10),
            ),
            Err(TransportError::PacketTooLarge { .. })
        ));
    }

    #[test]
    fn tuning_is_best_effort_and_reports_effective_values() {
        let transport = UdpTransport::bind(localhost(), 64).expect("localhost UDP must bind");
        let applied = transport.apply_tuning(super::SocketTuning::pcvr_server());
        // Kernels clamp to {w,r}mem_max, so only require a usable report.
        assert!(applied.send_buffer_bytes.is_some_and(|bytes| bytes > 0));
        assert!(applied.receive_buffer_bytes.is_some_and(|bytes| bytes > 0));
        assert!(applied.tos_applied);
        let untouched = transport.apply_tuning(super::SocketTuning::default());
        assert!(!untouched.tos_applied);
    }

    #[test]
    fn socket_buffers_and_poll_readable_operate_without_blocking() {
        let mut sender = UdpTransport::bind(localhost(), 128).expect("sender binds");
        let receiver = UdpTransport::bind(localhost(), 128).expect("receiver binds");
        let (snd, rcv) =
            receiver.configure_socket_buffers(Some(2 * 1024 * 1024), Some(4 * 1024 * 1024));
        assert!(snd.is_some_and(|v| v > 0));
        assert!(rcv.is_some_and(|v| v > 0));
        assert!(!receiver.poll_readable(std::time::Duration::ZERO));

        let dst = receiver.local_address().expect("receiver address");
        assert_eq!(
            sender
                .try_send_to(packet(b"ping"), dst, TimestampNs::new(ClockDomain::Pc, 1))
                .expect("send ping"),
            SendOutcome::Sent { bytes: 4 }
        );
        assert!(receiver.poll_readable(std::time::Duration::from_millis(50)));
    }
}
