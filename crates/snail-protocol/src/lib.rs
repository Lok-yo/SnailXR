#![doc = include_str!("../README.md")]

mod audio;
mod codec;
mod codec_v07;
mod codec_v08;
mod codec_v09;
mod codec_v10;
mod codec_v11;
mod codec_v12;
mod desktop;
mod discovery;
pub mod fec;
mod list;
mod messages;
mod settings;
mod ssw;
mod streamers;
mod types;
mod version;
mod wire;

pub use audio::{
    audio_payload_len_checked, AudioCodecId, AudioDirection, AUDIO_VOLUME_DEFAULT_PERCENT,
    AUDIO_VOLUME_RANGE, DEFAULT_AUDIO_FRAME_SAMPLES, DEFAULT_AUDIO_SAMPLE_RATE_HZ,
    MAX_AUDIO_FRAME_SAMPLES, MIC_GAIN_DEFAULT_PERCENT, MIC_GAIN_RANGE, MIN_AUDIO_FRAME_SAMPLES,
};
pub use codec::{
    decode_frame_metadata, decode_message, decode_message_prefix, encode_frame_metadata,
    encode_message, DecodeError, EncodeError,
};
pub use codec_v10::{MAX_DESKTOP_LAYER_SIDE, MIN_DESKTOP_LAYER_SIDE};
pub use desktop::{keyboard_v1_key_allowed, PointerButtonId, Source, SourceKind, StreamContent};
pub use discovery::{
    decode_discovery, encode_discovery, truncate_server_name, valid_server_name, DiscoveryError,
    DiscoveryPacket, DiscoveryProbe, ProtocolWindow, ServerBeacon, BEACON_FIXED_LEN,
    DISCOVERY_FORMAT, DISCOVERY_HEADER_LEN, DISCOVERY_MAGIC, DISCOVERY_PORT,
    MAX_DISCOVERY_DATAGRAM_BYTES, MAX_SERVER_NAME_BYTES,
};
pub use list::{ListItem, WireList, WireListIter};
pub use messages::{
    AudioPacket, ClientHello, ClientTelemetry, ClipCommand, ClockSyncComplete, ClockSyncRequest,
    ClockSyncResponse, DesktopLayerConfig, DesktopLayerStream, DesktopOverlay, Disconnect,
    Envelope, HapticFeedback, Heartbeat, KeyEvent, KeyframeRequest, Message, MotionFieldChunk,
    PairingChallenge, PairingResponse, PointerButton, PointerMotion, PointerScroll, ServerHello,
    SettingsQuery, SettingsResult, SettingsSnapshot, SettingsUpdate, SourceList, SourceSelect,
    SswTelemetry, StreamReady, StreamStart, StreamStop, StreamersStatus, TelemetryQuantiles,
    TrackingPacket, VideoFeedback, VideoPacket, VideoShardPacket,
};
pub use settings::{
    DESKTOP_BITRATE_DEFAULT_KBPS, DESKTOP_BITRATE_RANGE, DESKTOP_RESOLUTION_HEIGHTS,
    DESKTOP_RESOLUTION_RANGE, RejectReason, SettingApply, SettingDescriptor, SettingEntry, SettingId, SettingKind,
    SettingOutcome, SettingRange, SettingResult, SettingValue,
};
pub use ssw::{
    motion_field_decoded_len, motion_field_decoded_len_checked, MotionFieldEncoding,
    MotionFieldFlags, SSW_ESTIMATOR_RANGE, SSW_MODE_RANGE, SSW_MOTION_BUDGET_DEFAULT_KBPS,
    SSW_MOTION_BUDGET_RANGE,
};
pub use streamers::{
    ClipAction, ClipCodec, ClipQuality, ClipResult, SpectatorView, StreamersFlags,
    CLIP_CODEC_RANGE, CLIP_QUALITY_RANGE, CLIP_SECONDS_DEFAULT_INDEX, CLIP_SECONDS_OPTIONS,
    CLIP_SECONDS_RANGE, KNOWN_CLIP_CODEC_BITS, MAX_CLIP_SECONDS, SPECTATOR_HEIGHTS,
    SPECTATOR_RESOLUTION_DEFAULT_INDEX, SPECTATOR_RESOLUTION_RANGE, SPECTATOR_VIEW_RANGE,
};
pub use types::{
    CapabilityFlags, CodecId, CodecSet, ControllerState, DisconnectReason, EndpointCapabilities,
    FrameFlags, FrameMetadata, KeyframeReason, PoseFlags, ProtocolVersion, Sequence, StreamId,
    StreamProtocolConfiguration, StreamStopReason, TrackedPose, ViewLayout,
};
pub use version::{
    accepts_negotiated_version, capability_negotiated, current_version, interleaved_fec_negotiated,
    message_permitted, negotiate_version, negotiate_version_within, next_older_proposal,
};
pub use wire::{
    MessageType, AUDIO_MINOR, AUDIO_PACKET_HEADER_LEN, FRAME_METADATA_LEN, HEADER_LEN,
    INTERLEAVED_FEC_MINOR, LAN_DATAGRAM_BYTES, MAX_AUDIO_PACKET_PAYLOAD_BYTES,
    MAX_AUDIO_PAYLOAD_BYTES, MAX_CLIENT_NAME_BYTES, MAX_CONTROL_PAYLOAD_BYTES,
    MAX_ENCODED_FRAME_BYTES, MAX_RELIABLE_MESSAGE_BYTES, MAX_SETTINGS_SNAPSHOT_PAYLOAD_BYTES,
    MAX_SNAPSHOT_SETTINGS, MAX_SOURCES, MAX_SOURCE_LIST_PAYLOAD_BYTES, MAX_SOURCE_NAME_BYTES,
    MAX_TRACKING_PAYLOAD_BYTES, MAX_UPDATE_SETTINGS, MAX_VIDEO_DATA_BYTES,
    MAX_VIDEO_PACKETS_PER_FRAME, MAX_VIDEO_PAYLOAD_BYTES, MAX_VIDEO_SHARDS_PER_FRAME,
    MAX_VIDEO_SHARD_BYTES, MAX_VIDEO_SHARD_PAYLOAD_BYTES, MIN_PROTOCOL_MINOR,
    OLDEST_NEGOTIATED_MINOR, PROTOCOL_MAGIC, PROTOCOL_MAJOR, PROTOCOL_MINOR,
    SETTINGS_DESKTOP_MINOR, VIDEO_SHARD_FIXED_PAYLOAD_LEN,
};
pub use wire::{CLIP_COMMAND_LEN, SPACE_DRAG_MINOR, STREAMERS_MINOR, STREAMERS_STATUS_LEN};
pub use wire::{
    DESKTOP_LAYER_MINOR, DESKTOP_LAYER_STREAM_LEN, DESKTOP_OVERLAY_LEN, KEYBOARD_MINOR,
    KEY_EVENT_LEN, MAX_KEY_CODE, MAX_MOTION_CHUNKS, MAX_MOTION_FIELD_CHUNK_PAYLOAD_BYTES,
    MAX_MOTION_FIELD_DECODED, MAX_MOTION_GRID, MAX_MOTION_SOURCE_INTERVAL_NS,
    MIN_MOTION_SOURCE_INTERVAL_NS, MOTION_CHUNK_BYTES, MOTION_FIELD_CHUNK_HEADER_LEN, SSW_MINOR,
    SSW_TELEMETRY_LEN,
};
