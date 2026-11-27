//! Transport-level scheduling metadata, outcomes, and metrics.

use std::io;
use std::net::SocketAddr;

use snail_core::{FrameId, SessionId, TimestampNs};

/// Independent logical traffic classes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum Channel {
    /// Reliable ordered session transitions.
    Control = 0,
    /// Replaceable synchronization probes and completions.
    ClockSync = 1,
    /// Replaceable connection-health samples.
    Heartbeat = 2,
    /// Latest-state pose/input snapshots.
    Tracking = 3,
    /// Deadline-sensitive encoded frame fragments.
    Video = 4,
    /// Low-priority droppable observations.
    Telemetry = 5,
}

impl Channel {
    pub(crate) const COUNT: usize = 6;

    pub(crate) const fn index(self) -> usize {
        self as usize
    }
}

/// Remote delivery expectation for a logical channel.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DeliveryReliability {
    /// Transport must preserve delivery or report connection failure.
    Reliable,
    /// Loss is allowed and recovered by newer state or higher-level policy.
    BestEffort,
}

/// Ordering expectation at the receiving application.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OrderingPolicy {
    /// Every admitted item is processed in order.
    Ordered,
    /// Sequence numbers select only newer data.
    SequencedLatest,
}

/// Required action when bounded capacity is unavailable.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PressurePolicy {
    /// Reject the new item and preserve existing ordered work.
    RejectNewest,
    /// Replace older state with the newest complete value.
    ReplaceOlder,
    /// Drop data whose local deadline has already expired.
    DropExpired,
    /// Drop observations rather than delaying realtime channels.
    DropNewest,
}

/// Static semantics for one logical channel. Capacity remains explicit in its owner.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ChannelPolicy {
    /// Delivery contract.
    pub reliability: DeliveryReliability,
    /// Receiver ordering contract.
    pub ordering: OrderingPolicy,
    /// Smaller value is serviced first when work is simultaneously admissible.
    pub priority: u8,
    /// Required full-capacity behavior.
    pub pressure: PressurePolicy,
}

/// Returns the baseline M4 policy for a logical channel.
pub const fn channel_policy(channel: Channel) -> ChannelPolicy {
    match channel {
        Channel::Control => ChannelPolicy {
            reliability: DeliveryReliability::Reliable,
            ordering: OrderingPolicy::Ordered,
            priority: 1,
            pressure: PressurePolicy::RejectNewest,
        },
        Channel::ClockSync => ChannelPolicy {
            reliability: DeliveryReliability::BestEffort,
            ordering: OrderingPolicy::SequencedLatest,
            priority: 0,
            pressure: PressurePolicy::ReplaceOlder,
        },
        Channel::Heartbeat => ChannelPolicy {
            reliability: DeliveryReliability::BestEffort,
            ordering: OrderingPolicy::SequencedLatest,
            priority: 1,
            pressure: PressurePolicy::ReplaceOlder,
        },
        Channel::Tracking => ChannelPolicy {
            reliability: DeliveryReliability::BestEffort,
            ordering: OrderingPolicy::SequencedLatest,
            priority: 0,
            pressure: PressurePolicy::ReplaceOlder,
        },
        Channel::Video => ChannelPolicy {
            reliability: DeliveryReliability::BestEffort,
            ordering: OrderingPolicy::SequencedLatest,
            priority: 2,
            pressure: PressurePolicy::DropExpired,
        },
        Channel::Telemetry => ChannelPolicy {
            reliability: DeliveryReliability::BestEffort,
            ordering: OrderingPolicy::SequencedLatest,
            priority: 3,
            pressure: PressurePolicy::ReplaceOlder,
        },
    }
}

/// Caller-owned bytes plus transport-neutral scheduling context.
///
/// Send calls are synchronous with respect to this borrow: an implementation
/// must not retain `bytes` after returning. `frame_id` enables cancellation and
/// accounting without requiring the transport to parse protocol bytes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RealtimePacket<'a> {
    /// Logical service class.
    pub channel: Channel,
    /// Session generation associated with these bytes.
    pub session_id: SessionId,
    /// Channel-local sequence value.
    pub sequence: u32,
    /// Optional frame cancellation/accounting key.
    pub frame_id: Option<FrameId>,
    /// Local send deadline; expired work is rejected before entering the socket.
    pub deadline: Option<TimestampNs>,
    /// Complete datagram bytes retained by the caller.
    pub bytes: &'a [u8],
}

/// Nonblocking send result.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SendOutcome {
    /// Complete datagram entered the operating-system socket API.
    Sent {
        /// Datagram bytes accepted by the socket.
        bytes: usize,
    },
    /// Kernel admission would block; caller still owns the packet and retry policy.
    WouldBlock,
    /// Packet was not submitted because its local deadline had passed.
    DroppedExpired,
}

/// Nonblocking datagram receive result.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ReceiveOutcome {
    /// One complete datagram was copied into the caller buffer.
    Received {
        /// Number of bytes written.
        bytes: usize,
        /// Source endpoint.
        peer: SocketAddr,
    },
    /// No datagram was currently available.
    WouldBlock,
}

/// Per-channel counters owned by the transport producer.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ChannelMetrics {
    /// Successfully admitted outbound items.
    pub sent_packets: u64,
    /// Successfully admitted outbound bytes.
    pub sent_bytes: u64,
    /// Inbound items classified by the application.
    pub received_packets: u64,
    /// Inbound bytes classified by the application.
    pub received_bytes: u64,
    /// Socket admissions that would have blocked.
    pub would_block: u64,
    /// Items discarded because their deadline expired.
    pub expired: u64,
    /// Items rejected by an application-owned bounded queue.
    pub queue_rejections: u64,
    /// Older values replaced under latest-state semantics.
    pub replaced: u64,
    /// Duplicate sequence values observed by the application.
    pub duplicates: u64,
    /// Older/reordered sequence values observed by the application.
    pub reordered: u64,
}

/// Fixed-size metrics snapshot with no exporter dependency.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct TransportMetrics {
    channels: [ChannelMetrics; Channel::COUNT],
    /// Raw datagrams received before protocol classification.
    pub raw_received_datagrams: u64,
    /// Raw bytes received before protocol classification.
    pub raw_received_bytes: u64,
    /// Datagram or control frames rejected for exceeding configured size.
    pub oversized_packets: u64,
    /// Datagrams rejected by session or protocol validation.
    pub invalid_datagrams: u64,
}

impl TransportMetrics {
    /// Snapshot for one logical channel.
    pub const fn channel(&self, channel: Channel) -> ChannelMetrics {
        self.channels[channel.index()]
    }

    /// Records a successfully classified inbound message.
    pub fn record_received(&mut self, channel: Channel, bytes: usize) {
        let metrics = &mut self.channels[channel.index()];
        metrics.received_packets = metrics.received_packets.saturating_add(1);
        metrics.received_bytes = metrics
            .received_bytes
            .saturating_add(u64::try_from(bytes).unwrap_or(u64::MAX));
    }

    /// Records an application queue rejection.
    pub fn record_queue_rejection(&mut self, channel: Channel) {
        let metrics = &mut self.channels[channel.index()];
        metrics.queue_rejections = metrics.queue_rejections.saturating_add(1);
    }

    /// Records replacement of stale state.
    pub fn record_replaced(&mut self, channel: Channel) {
        let metrics = &mut self.channels[channel.index()];
        metrics.replaced = metrics.replaced.saturating_add(1);
    }

    /// Records a duplicate received sequence.
    pub fn record_duplicate(&mut self, channel: Channel) {
        let metrics = &mut self.channels[channel.index()];
        metrics.duplicates = metrics.duplicates.saturating_add(1);
    }

    /// Records an older/reordered received sequence.
    pub fn record_reordered(&mut self, channel: Channel) {
        let metrics = &mut self.channels[channel.index()];
        metrics.reordered = metrics.reordered.saturating_add(1);
    }

    pub(crate) fn record_sent(&mut self, channel: Channel, bytes: usize) {
        let metrics = &mut self.channels[channel.index()];
        metrics.sent_packets = metrics.sent_packets.saturating_add(1);
        metrics.sent_bytes = metrics
            .sent_bytes
            .saturating_add(u64::try_from(bytes).unwrap_or(u64::MAX));
    }

    pub(crate) fn record_would_block(&mut self, channel: Channel) {
        let metrics = &mut self.channels[channel.index()];
        metrics.would_block = metrics.would_block.saturating_add(1);
    }

    pub(crate) fn record_expired(&mut self, channel: Channel) {
        let metrics = &mut self.channels[channel.index()];
        metrics.expired = metrics.expired.saturating_add(1);
    }

    pub(crate) fn record_invalid_datagram(&mut self) {
        self.invalid_datagrams = self.invalid_datagrams.saturating_add(1);
    }
}

/// Transport configuration, socket, or admission failure.
#[derive(Debug)]
pub enum TransportError {
    /// A configurable bound is zero or exceeds the implementation ceiling.
    InvalidConfiguration(&'static str),
    /// Packet contains no bytes.
    EmptyPacket,
    /// Datagram exceeds the configured transport bound.
    PacketTooLarge {
        /// Packet size supplied by caller.
        actual: usize,
        /// Configured maximum.
        maximum: usize,
    },
    /// Receive buffer is smaller than the configured maximum datagram.
    ReceiveBufferTooSmall {
        /// Buffer size supplied by caller.
        actual: usize,
        /// Required size.
        required: usize,
    },
    /// Deadline and local `now` use different clocks.
    ClockDomainMismatch,
    /// A datagram socket reported a partial send, which is not a valid success.
    PartialDatagram {
        /// Bytes accepted by the socket.
        sent: usize,
        /// Complete datagram size.
        expected: usize,
    },
    /// One bounded control frame is already pending.
    ControlBackpressured,
    /// Reliable control stream reached EOF.
    ConnectionClosed,
    /// Operating-system socket error.
    Io(io::Error),
}

impl core::fmt::Display for TransportError {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::InvalidConfiguration(field) => {
                write!(formatter, "invalid transport configuration: {field}")
            }
            Self::EmptyPacket => formatter.write_str("transport packet must not be empty"),
            Self::PacketTooLarge { actual, maximum } => {
                write!(
                    formatter,
                    "packet size {actual} exceeds configured {maximum}"
                )
            }
            Self::ReceiveBufferTooSmall { actual, required } => {
                write!(
                    formatter,
                    "receive buffer {actual} is smaller than {required}"
                )
            }
            Self::ClockDomainMismatch => {
                formatter.write_str("send deadline and local time use different clocks")
            }
            Self::PartialDatagram { sent, expected } => {
                write!(
                    formatter,
                    "partial datagram send: {sent} of {expected} bytes"
                )
            }
            Self::ControlBackpressured => {
                formatter.write_str("one reliable control frame is already pending")
            }
            Self::ConnectionClosed => formatter.write_str("reliable control connection closed"),
            Self::Io(error) => write!(formatter, "transport I/O error: {error}"),
        }
    }
}

impl std::error::Error for TransportError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            _ => None,
        }
    }
}

impl From<io::Error> for TransportError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

#[cfg(test)]
mod tests {
    use super::{channel_policy, Channel, OrderingPolicy, PressurePolicy};

    #[test]
    fn telemetry_preserves_latest_snapshot_semantics_under_pressure() {
        let policy = channel_policy(Channel::Telemetry);
        assert_eq!(policy.ordering, OrderingPolicy::SequencedLatest);
        assert_eq!(policy.pressure, PressurePolicy::ReplaceOlder);
    }
}
