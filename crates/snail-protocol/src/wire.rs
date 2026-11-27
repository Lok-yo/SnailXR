//! Stable envelope constants and message tags through v0.12.

use crate::messages::Message;
use crate::types::CapabilityFlags;

/// Literal bytes at the start of every SnailXR message.
pub const PROTOCOL_MAGIC: [u8; 4] = *b"SNXR";

/// Current structurally incompatible protocol generation.
pub const PROTOCOL_MAJOR: u16 = 0;

/// Current backwards-compatible protocol revision.
pub const PROTOCOL_MINOR: u16 = 13;

/// Oldest minor revision understood by this implementation.
pub const MIN_PROTOCOL_MINOR: u16 = 1;

/// Oldest minor revision that SnailXR applications negotiate for a live session.
///
/// `v0.5` is the oldest revision shipped by both Quest APKs and PC servers that
/// carry [`crate::VideoShardPacket`]. The codec still decodes older minors for
/// tools and fixtures, but [`crate::negotiate_version`] never selects them.
pub const OLDEST_NEGOTIATED_MINOR: u16 = 5;

/// First minor revision whose XOR parity groups are defined as interleaved.
pub const INTERLEAVED_FEC_MINOR: u16 = 6;

/// First minor with settings, desktop source, pointer and pairing messages,
/// and with [`crate::StreamContent`] appended to `StreamStart` (RFC-0006).
pub const SETTINGS_DESKTOP_MINOR: u16 = 7;

/// First minor with the synchronous spacewarp messages `MotionFieldChunk`
/// and `SswTelemetry` (RFC-0007).
pub const SSW_MINOR: u16 = 8;

/// First minor with bidirectional `AudioPacket` datagrams (`AUDIO_V1`,
/// `MIC_V1`, RFC-0008).
pub const AUDIO_MINOR: u16 = 9;

/// First minor with the native desktop layer stream `DesktopLayerStream`
/// (`DESKTOP_LAYER_V1`).
pub const DESKTOP_LAYER_MINOR: u16 = 10;

/// First minor with virtual keyboard `KeyEvent` messages (`KEYBOARD_V1`, RFC-0009).
pub const KEYBOARD_MINOR: u16 = 11;

/// First minor with the clip replay buffer and OBS mirror messages
/// (`STREAMERS_V1`, RFC-0010).
pub const STREAMERS_MINOR: u16 = 12;

/// First minor with the synthetic space drag button bits (`SPACE_DRAG_V1`).
/// No new messages: the bits ride in `ControllerState.buttons`.
pub const SPACE_DRAG_MINOR: u16 = 13;

/// Exact encoded size of the common envelope.
pub const HEADER_LEN: usize = 32;

/// Maximum UTF-8 client name size in bytes.
pub const MAX_CLIENT_NAME_BYTES: usize = 64;

/// Maximum payload for a control, heartbeat, or clock-sync message.
pub const MAX_CONTROL_PAYLOAD_BYTES: usize = 512;

/// Maximum payload for one tracking snapshot.
pub const MAX_TRACKING_PAYLOAD_BYTES: usize = 256;

/// Maximum encoded-video bytes carried by one packet.
///
/// This experimental v0.1 value avoids assuming an Ethernet MTU and can be
/// changed only with a protocol compatibility and packet-size review.
pub const MAX_VIDEO_DATA_BYTES: usize = 1_200;

/// Maximum complete encoded frame size accepted by the v0.1 parser.
pub const MAX_ENCODED_FRAME_BYTES: u32 = 16 * 1024 * 1024;

/// Maximum number of fragments declared for one frame.
pub const MAX_VIDEO_PACKETS_PER_FRAME: u16 = 16_384;

/// Fixed v0.1 video metadata plus the maximum encoded-video fragment.
pub const MAX_VIDEO_PAYLOAD_BYTES: usize = 1_319;

/// Exact serialized byte length of [`crate::FrameMetadata`].
pub const FRAME_METADATA_LEN: usize = 97;

/// Conservative IPv4 LAN UDP application datagram size (below `1472 B` Ethernet payload limit).
pub const LAN_DATAGRAM_BYTES: usize = 1_420;

/// Fixed `v0.5` payload header bytes in one [`crate::VideoShardPacket`].
pub const VIDEO_SHARD_FIXED_PAYLOAD_LEN: usize = 46;

/// Maximum encoded/parity shard payload carried in one `1420 B` LAN [`crate::VideoShardPacket`].
pub const MAX_VIDEO_SHARD_BYTES: usize =
    LAN_DATAGRAM_BYTES - HEADER_LEN - VIDEO_SHARD_FIXED_PAYLOAD_LEN;

/// Maximum payload length for [`MessageType::VideoShard`] after [`HEADER_LEN`].
pub const MAX_VIDEO_SHARD_PAYLOAD_BYTES: usize =
    VIDEO_SHARD_FIXED_PAYLOAD_LEN + MAX_VIDEO_SHARD_BYTES;

/// Maximum shard count (data + parity) permitted for one frame.
pub const MAX_VIDEO_SHARDS_PER_FRAME: u16 = 16_384;

/// Maximum settings in one [`crate::SettingsSnapshot`].
pub const MAX_SNAPSHOT_SETTINGS: usize = 64;

/// Maximum changes in one [`crate::SettingsUpdate`] (and results in its answer).
pub const MAX_UPDATE_SETTINGS: usize = 16;

/// Maximum sources in one [`crate::SourceList`].
pub const MAX_SOURCES: usize = 32;

/// Maximum UTF-8 source name size in bytes.
pub const MAX_SOURCE_NAME_BYTES: usize = 64;

pub(crate) const SETTING_ENTRY_LEN: usize = 2 + 1 + 4;
pub(crate) const SETTING_DESCRIPTOR_LEN: usize = 2 + 1 + 1 + 4 * 4;
pub(crate) const SETTING_RESULT_LEN: usize = 2 + 1 + 1;
pub(crate) const SOURCE_FIXED_LEN: usize = 4 + 1 + 4 + 4 + 4 + 1;

/// Maximum payload length for [`MessageType::SettingsSnapshot`].
pub const MAX_SETTINGS_SNAPSHOT_PAYLOAD_BYTES: usize =
    4 + 4 + 1 + MAX_SNAPSHOT_SETTINGS * SETTING_DESCRIPTOR_LEN;

/// Maximum payload length for [`MessageType::SourceList`].
pub const MAX_SOURCE_LIST_PAYLOAD_BYTES: usize =
    4 + 1 + MAX_SOURCES * (SOURCE_FIXED_LEN + MAX_SOURCE_NAME_BYTES);

/// Largest complete message sent on the reliable control stream, envelope
/// included. A v0.7 endpoint that negotiates `SETTINGS_V1` or `DESKTOP_V1`
/// must accept control frames of this size.
pub const MAX_RELIABLE_MESSAGE_BYTES: usize = HEADER_LEN + MAX_SOURCE_LIST_PAYLOAD_BYTES;

/// Fixed header bytes of one [`crate::MotionFieldChunk`] before its payload slice.
pub const MOTION_FIELD_CHUNK_HEADER_LEN: usize = 36;

/// Compressed motion-field bytes carried by every chunk except the last one,
/// so that a complete chunk fills one `1420 B` LAN datagram.
pub const MOTION_CHUNK_BYTES: usize =
    LAN_DATAGRAM_BYTES - HEADER_LEN - MOTION_FIELD_CHUNK_HEADER_LEN;

/// Maximum chunks of one motion field.
pub const MAX_MOTION_CHUNKS: u8 = 48;

/// Maximum blocks per eye in either grid dimension.
pub const MAX_MOTION_GRID: u8 = 160;

/// Largest decompressed motion field: `2B + ceil(B / 4)` bytes for
/// `B = eyes * grid_w * grid_h` blocks.
pub const MAX_MOTION_FIELD_DECODED: usize = 65_536;

/// Shortest `source_interval_ns` of a motion field (1 ms).
pub const MIN_MOTION_SOURCE_INTERVAL_NS: u32 = 1_000_000;

/// Longest `source_interval_ns` of a motion field (100 ms).
pub const MAX_MOTION_SOURCE_INTERVAL_NS: u32 = 100_000_000;

/// Maximum payload length for [`MessageType::MotionFieldChunk`] after [`HEADER_LEN`].
pub const MAX_MOTION_FIELD_CHUNK_PAYLOAD_BYTES: usize =
    MOTION_FIELD_CHUNK_HEADER_LEN + MOTION_CHUNK_BYTES;

/// Exact payload length of [`crate::SswTelemetry`].
pub const SSW_TELEMETRY_LEN: usize = 12 * 4;

/// Fixed header bytes of one [`crate::AudioPacket`] before its PCM payload slice.
pub const AUDIO_PACKET_HEADER_LEN: usize = 16;

/// Maximum PCM bytes carried by one [`crate::AudioPacket`] (`340 * 2 * 2 = 1360`).
pub const MAX_AUDIO_PAYLOAD_BYTES: usize = (crate::audio::MAX_AUDIO_FRAME_SAMPLES as usize) * 2 * 2;

/// Maximum payload length for [`MessageType::AudioPacket`] after [`HEADER_LEN`].
pub const MAX_AUDIO_PACKET_PAYLOAD_BYTES: usize = AUDIO_PACKET_HEADER_LEN + MAX_AUDIO_PAYLOAD_BYTES;

/// Exact payload length of [`crate::DesktopOverlay`].
pub const DESKTOP_OVERLAY_LEN: usize = 4 + 4 + 1 + 3 * 4 + 4 * 4 + 2 * 4;

/// Exact payload length of [`crate::DesktopLayerStream`].
pub const DESKTOP_LAYER_STREAM_LEN: usize = 4 + 4 + 4 + 8 + 1 + 1 + 2 + 2 + 4;

/// Exact payload length of [`crate::KeyEvent`] (`sequence u32`, `key u16`, `pressed u8`).
pub const KEY_EVENT_LEN: usize = 4 + 2 + 1;

/// Highest Linux evdev `KEY_*` code accepted on the wire (`KEY_MAX = 0x2ff`).
pub const MAX_KEY_CODE: u16 = 0x2ff;

/// Exact payload length of [`crate::ClipCommand`] (`sequence u32`, `action u8`,
/// three reserved zero bytes).
pub const CLIP_COMMAND_LEN: usize = 4 + 1 + 3;

/// Exact payload length of [`crate::StreamersStatus`].
pub const STREAMERS_STATUS_LEN: usize = 4 + 1 + 1 + 1 + 1 + 4 + 4 + 4 + 2 + 2;

pub(crate) const FLAG_REQUIRES_NEWER_MINOR: u8 = 1 << 0;
pub(crate) const KNOWN_HEADER_FLAGS: u8 = FLAG_REQUIRES_NEWER_MINOR;

/// Stable wire discriminants through v0.12.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum MessageType {
    /// [`crate::ClientHello`]
    ClientHello = 1,
    /// [`crate::ServerHello`]
    ServerHello = 2,
    /// [`crate::Heartbeat`]
    Heartbeat = 3,
    /// [`crate::ClockSyncRequest`]
    ClockSyncRequest = 4,
    /// [`crate::ClockSyncResponse`]
    ClockSyncResponse = 5,
    /// [`crate::TrackingPacket`]
    Tracking = 6,
    /// [`crate::Disconnect`]
    Disconnect = 7,
    /// [`crate::StreamStart`]
    StreamStart = 8,
    /// [`crate::StreamReady`]
    StreamReady = 9,
    /// [`crate::VideoPacket`]
    Video = 10,
    /// [`crate::KeyframeRequest`]
    KeyframeRequest = 11,
    /// [`crate::StreamStop`]
    StreamStop = 12,
    /// [`crate::ClockSyncComplete`]
    ClockSyncComplete = 13,
    /// [`crate::VideoFeedback`]
    VideoFeedback = 14,
    /// [`crate::HapticFeedback`]
    HapticFeedback = 15,
    /// [`crate::ClientTelemetry`]
    ClientTelemetry = 16,
    /// [`crate::VideoShardPacket`]
    VideoShard = 17,
    /// [`crate::SettingsQuery`]
    SettingsQuery = 18,
    /// [`crate::SettingsSnapshot`]
    SettingsSnapshot = 19,
    /// [`crate::SettingsUpdate`]
    SettingsUpdate = 20,
    /// [`crate::SettingsResult`]
    SettingsResult = 21,
    /// [`crate::SourceList`]
    SourceList = 22,
    /// [`crate::SourceSelect`]
    SourceSelect = 23,
    /// [`crate::PointerMotion`]
    PointerMotion = 24,
    /// [`crate::PointerButton`]
    PointerButton = 25,
    /// [`crate::PointerScroll`]
    PointerScroll = 26,
    /// [`crate::PairingChallenge`]
    PairingChallenge = 27,
    /// [`crate::PairingResponse`]
    PairingResponse = 28,
    /// [`crate::MotionFieldChunk`]
    MotionFieldChunk = 29,
    /// [`crate::SswTelemetry`]
    SswTelemetry = 30,
    /// [`crate::AudioPacket`]
    AudioPacket = 31,
    /// [`crate::DesktopOverlay`]
    DesktopOverlay = 32,
    /// [`crate::DesktopLayerStream`]
    DesktopLayerStream = 33,
    /// [`crate::KeyEvent`]
    KeyEvent = 34,
    // 35 and 36 are left for the estimated body trackers (`BodyCommand`,
    // `BodyStatus`).
    /// [`crate::ClipCommand`]
    ClipCommand = 37,
    /// [`crate::StreamersStatus`]
    StreamersStatus = 38,
}

impl MessageType {
    /// Tag of a typed message.
    pub(crate) const fn of(message: &Message<'_>) -> Self {
        match message {
            Message::ClientHello(_) => Self::ClientHello,
            Message::ServerHello(_) => Self::ServerHello,
            Message::Heartbeat(_) => Self::Heartbeat,
            Message::ClockSyncRequest(_) => Self::ClockSyncRequest,
            Message::ClockSyncResponse(_) => Self::ClockSyncResponse,
            Message::ClockSyncComplete(_) => Self::ClockSyncComplete,
            Message::Tracking(_) => Self::Tracking,
            Message::Disconnect(_) => Self::Disconnect,
            Message::StreamStart(_) => Self::StreamStart,
            Message::StreamReady(_) => Self::StreamReady,
            Message::Video(_) => Self::Video,
            Message::KeyframeRequest(_) => Self::KeyframeRequest,
            Message::VideoFeedback(_) => Self::VideoFeedback,
            Message::StreamStop(_) => Self::StreamStop,
            Message::HapticFeedback(_) => Self::HapticFeedback,
            Message::ClientTelemetry(_) => Self::ClientTelemetry,
            Message::VideoShard(_) => Self::VideoShard,
            Message::SettingsQuery(_) => Self::SettingsQuery,
            Message::SettingsSnapshot(_) => Self::SettingsSnapshot,
            Message::SettingsUpdate(_) => Self::SettingsUpdate,
            Message::SettingsResult(_) => Self::SettingsResult,
            Message::SourceList(_) => Self::SourceList,
            Message::SourceSelect(_) => Self::SourceSelect,
            Message::PointerMotion(_) => Self::PointerMotion,
            Message::PointerButton(_) => Self::PointerButton,
            Message::PointerScroll(_) => Self::PointerScroll,
            Message::PairingChallenge(_) => Self::PairingChallenge,
            Message::PairingResponse(_) => Self::PairingResponse,
            Message::MotionFieldChunk(_) => Self::MotionFieldChunk,
            Message::SswTelemetry(_) => Self::SswTelemetry,
            Message::AudioPacket(_) => Self::AudioPacket,
            Message::DesktopOverlay(_) => Self::DesktopOverlay,
            Message::DesktopLayerStream(_) => Self::DesktopLayerStream,
            Message::KeyEvent(_) => Self::KeyEvent,
            Message::ClipCommand(_) => Self::ClipCommand,
            Message::StreamersStatus(_) => Self::StreamersStatus,
        }
    }

    pub(crate) const fn from_wire(value: u8) -> Option<Self> {
        match value {
            1 => Some(Self::ClientHello),
            2 => Some(Self::ServerHello),
            3 => Some(Self::Heartbeat),
            4 => Some(Self::ClockSyncRequest),
            5 => Some(Self::ClockSyncResponse),
            6 => Some(Self::Tracking),
            7 => Some(Self::Disconnect),
            8 => Some(Self::StreamStart),
            9 => Some(Self::StreamReady),
            10 => Some(Self::Video),
            11 => Some(Self::KeyframeRequest),
            12 => Some(Self::StreamStop),
            13 => Some(Self::ClockSyncComplete),
            14 => Some(Self::VideoFeedback),
            15 => Some(Self::HapticFeedback),
            16 => Some(Self::ClientTelemetry),
            17 => Some(Self::VideoShard),
            18 => Some(Self::SettingsQuery),
            19 => Some(Self::SettingsSnapshot),
            20 => Some(Self::SettingsUpdate),
            21 => Some(Self::SettingsResult),
            22 => Some(Self::SourceList),
            23 => Some(Self::SourceSelect),
            24 => Some(Self::PointerMotion),
            25 => Some(Self::PointerButton),
            26 => Some(Self::PointerScroll),
            27 => Some(Self::PairingChallenge),
            28 => Some(Self::PairingResponse),
            29 => Some(Self::MotionFieldChunk),
            30 => Some(Self::SswTelemetry),
            31 => Some(Self::AudioPacket),
            32 => Some(Self::DesktopOverlay),
            33 => Some(Self::DesktopLayerStream),
            34 => Some(Self::KeyEvent),
            37 => Some(Self::ClipCommand),
            38 => Some(Self::StreamersStatus),
            _ => None,
        }
    }

    pub(crate) const fn maximum_payload_len(self) -> usize {
        match self {
            Self::Tracking => MAX_TRACKING_PAYLOAD_BYTES,
            Self::Video => MAX_VIDEO_PAYLOAD_BYTES,
            Self::VideoShard => MAX_VIDEO_SHARD_PAYLOAD_BYTES,
            Self::SettingsSnapshot => MAX_SETTINGS_SNAPSHOT_PAYLOAD_BYTES,
            Self::SourceList => MAX_SOURCE_LIST_PAYLOAD_BYTES,
            Self::MotionFieldChunk => MAX_MOTION_FIELD_CHUNK_PAYLOAD_BYTES,
            Self::AudioPacket => MAX_AUDIO_PACKET_PAYLOAD_BYTES,
            _ => MAX_CONTROL_PAYLOAD_BYTES,
        }
    }

    pub(crate) const fn introduced_minor(self) -> u16 {
        match self {
            Self::ClockSyncComplete => 2,
            Self::VideoFeedback => 3,
            Self::HapticFeedback => 4,
            Self::ClientTelemetry | Self::VideoShard => 5,
            Self::SettingsQuery
            | Self::SettingsSnapshot
            | Self::SettingsUpdate
            | Self::SettingsResult
            | Self::SourceList
            | Self::SourceSelect
            | Self::PointerMotion
            | Self::PointerButton
            | Self::PointerScroll
            | Self::PairingChallenge
            | Self::PairingResponse => SETTINGS_DESKTOP_MINOR,
            Self::MotionFieldChunk | Self::SswTelemetry => SSW_MINOR,
            Self::AudioPacket | Self::DesktopOverlay => AUDIO_MINOR,
            Self::DesktopLayerStream => DESKTOP_LAYER_MINOR,
            Self::KeyEvent => KEYBOARD_MINOR,
            Self::ClipCommand | Self::StreamersStatus => STREAMERS_MINOR,
            _ => 1,
        }
    }

    /// Capability both peers must have negotiated before this message may be
    /// sent, or [`CapabilityFlags::NONE`] for messages that need none.
    pub(crate) const fn required_capability(self) -> CapabilityFlags {
        match self {
            Self::SettingsQuery
            | Self::SettingsSnapshot
            | Self::SettingsUpdate
            | Self::SettingsResult => CapabilityFlags::SETTINGS_V1,
            Self::SourceList | Self::SourceSelect => CapabilityFlags::DESKTOP_V1,
            Self::PointerMotion | Self::PointerButton | Self::PointerScroll => {
                CapabilityFlags::POINTER_V1
            }
            Self::PairingChallenge | Self::PairingResponse => CapabilityFlags::PAIRING_V1,
            Self::MotionFieldChunk | Self::SswTelemetry => CapabilityFlags::SSW_V1,
            Self::AudioPacket => CapabilityFlags::AUDIO_V1,
            Self::DesktopOverlay => CapabilityFlags::DESKTOP_OVERLAY_V1,
            Self::DesktopLayerStream => CapabilityFlags::DESKTOP_LAYER_V1,
            Self::KeyEvent => CapabilityFlags::KEYBOARD_V1,
            Self::ClipCommand | Self::StreamersStatus => CapabilityFlags::STREAMERS_V1,
            _ => CapabilityFlags::NONE,
        }
    }
}
