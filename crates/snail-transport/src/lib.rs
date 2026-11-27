#![doc = include_str!("../README.md")]
#![deny(unsafe_code)]

mod control;
mod queue;
mod types;
mod udp;

pub use control::{
    ControlReceiveOutcome, ControlSendOutcome, TcpControlStream, MAX_CONTROL_FRAME_BYTES,
};
pub use queue::{BoundedQueue, LatestValue, QueueConfigurationError, QueueFull};
pub use types::{
    channel_policy, Channel, ChannelMetrics, ChannelPolicy, DeliveryReliability, OrderingPolicy,
    PressurePolicy, RealtimePacket, ReceiveOutcome, SendOutcome, TransportError, TransportMetrics,
};
pub use udp::{
    AppliedSocketTuning, SocketTuning, UdpTransport, MAX_UDP_DATAGRAM_BYTES,
    TOS_INTERACTIVE_VIDEO_AF41, TOS_REALTIME_EF,
};
