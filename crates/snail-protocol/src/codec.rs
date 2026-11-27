//! Allocation-free SnailXR wire encoder and decoder.

use core::fmt;

use snail_core::{
    Capabilities, ClockDomain, ControllerId, FrameId, Pose, SessionId, StreamConfiguration,
    TimestampNs,
};

use crate::codec_v07;
use crate::codec_v08;
use crate::codec_v09;
use crate::codec_v10;
use crate::codec_v11;
use crate::codec_v12;
use crate::desktop::StreamContent;
use crate::messages::{
    ClientHello, ClientTelemetry, ClockSyncComplete, ClockSyncRequest, ClockSyncResponse,
    Disconnect, Envelope, HapticFeedback, Heartbeat, KeyframeRequest, Message, ServerHello,
    StreamReady, StreamStart, StreamStop, TelemetryQuantiles, TrackingPacket, VideoFeedback,
    VideoPacket, VideoShardPacket,
};
use crate::types::{
    CapabilityFlags, CodecId, CodecSet, ControllerState, DisconnectReason, EndpointCapabilities,
    FrameFlags, FrameMetadata, KeyframeReason, PoseFlags, ProtocolVersion, Sequence, StreamId,
    StreamProtocolConfiguration, StreamStopReason, TrackedPose, ViewLayout,
};
use crate::wire::{
    MessageType, FLAG_REQUIRES_NEWER_MINOR, FRAME_METADATA_LEN, HEADER_LEN, INTERLEAVED_FEC_MINOR,
    KNOWN_HEADER_FLAGS, MAX_CLIENT_NAME_BYTES, MAX_ENCODED_FRAME_BYTES, MAX_VIDEO_DATA_BYTES,
    MAX_VIDEO_PACKETS_PER_FRAME, MAX_VIDEO_SHARDS_PER_FRAME, MAX_VIDEO_SHARD_BYTES,
    MIN_PROTOCOL_MINOR, PROTOCOL_MAGIC, PROTOCOL_MAJOR, PROTOCOL_MINOR, SETTINGS_DESKTOP_MINOR,
    VIDEO_SHARD_FIXED_PAYLOAD_LEN,
};

const CAPABILITIES_LEN: usize = 36;
const TIMESTAMP_LEN: usize = 9;
const POSE_LEN: usize = 52;
const TRACKED_POSE_LEN: usize = POSE_LEN + 2;
const CONTROLLER_LEN: usize = 76;
const STREAM_CONFIGURATION_LEN: usize = 22;
const STREAM_START_LEGACY_LEN: usize = 20 + STREAM_CONFIGURATION_LEN;
const STREAM_CONTENT_LEN: usize = 1 + 4;
const VIDEO_FIXED_PAYLOAD_LEN: usize = 4 + 4 + FRAME_METADATA_LEN + 2 + 2 + 4 + 4 + 2;
const VIDEO_FEEDBACK_PAYLOAD_LEN: usize = 4 + 4 + TIMESTAMP_LEN + 8 + 8 + 8 + 4 + 4 + 8 + 8 + 4;
const HAPTIC_FEEDBACK_PAYLOAD_LEN: usize = 4 + 2 + 8 + 4 + 4;
const TELEMETRY_QUANTILES_LEN: usize = 8 + 2 + 8 + 8 + 8 + 8;
const CLIENT_TELEMETRY_PAYLOAD_LEN: usize =
    4 + 4 + TIMESTAMP_LEN + 8 + 8 + 8 + 6 * TELEMETRY_QUANTILES_LEN;
const ORIENTATION_TOLERANCE: f32 = 0.01;
const TRACKING_GENERATION_MINOR: u16 = 4;

const fn message_requires_known_suffix(
    message_type: MessageType,
    version: ProtocolVersion,
) -> bool {
    let since = match message_type {
        MessageType::Tracking => TRACKING_GENERATION_MINOR,
        MessageType::StreamStart => SETTINGS_DESKTOP_MINOR,
        _ => return false,
    };
    version.minor >= since && version.minor <= PROTOCOL_MINOR
}

const fn pose_flags_valid_for_version(flags: PoseFlags, version: ProtocolVersion) -> bool {
    if version.minor < TRACKING_GENERATION_MINOR {
        return flags.bits() & !PoseFlags::LEGACY_KNOWN_BITS == 0;
    }

    let position_tracked = flags.contains(PoseFlags::POSITION_TRACKED);
    let orientation_tracked = flags.contains(PoseFlags::ORIENTATION_TRACKED);
    let summary_tracked = flags.contains(PoseFlags::TRACKED);

    (!position_tracked || flags.contains(PoseFlags::POSITION_VALID))
        && (!orientation_tracked || flags.contains(PoseFlags::ORIENTATION_VALID))
        && summary_tracked == (position_tracked && orientation_tracked)
}

/// Failure to encode an invalid value or fit it in a caller-provided buffer.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EncodeError {
    /// This encoder only emits supported protocol versions.
    UnsupportedVersion(ProtocolVersion),
    /// Session identity does not match the message semantics.
    InvalidSession,
    /// One named field violates the supported protocol contract.
    InvalidField(&'static str),
    /// The output slice cannot hold the complete message.
    BufferTooSmall {
        /// Required number of bytes.
        needed: usize,
        /// Available number of bytes.
        available: usize,
    },
}

impl fmt::Display for EncodeError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsupportedVersion(version) => write!(
                formatter,
                "cannot encode protocol version {}.{}",
                version.major, version.minor
            ),
            Self::InvalidSession => formatter.write_str("invalid session identity for message"),
            Self::InvalidField(field) => write!(formatter, "invalid protocol field: {field}"),
            Self::BufferTooSmall { needed, available } => write!(
                formatter,
                "output buffer needs {needed} bytes but has {available}"
            ),
        }
    }
}

impl std::error::Error for EncodeError {}

/// Rejection of malformed, oversized, or incompatible wire input.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DecodeError {
    /// Input ends before a declared field or frame does.
    Truncated {
        /// Minimum required number of bytes.
        needed: usize,
        /// Bytes currently available.
        available: usize,
    },
    /// The first four bytes are not literal `SNXR`.
    InvalidMagic,
    /// The major version is structurally incompatible.
    UnsupportedMajor(u16),
    /// The minor version cannot be interpreted safely.
    UnsupportedMinor(u16),
    /// Header flags contain invalid or unsupported requirements.
    InvalidHeaderFlags(u8),
    /// Reserved header bytes were nonzero.
    InvalidReservedBytes,
    /// Message discriminant is not known in this implementation.
    UnknownMessageType(u8),
    /// Declared payload exceeds the per-message limit.
    PayloadTooLarge {
        /// Declared payload length.
        declared: usize,
        /// Maximum for this message type.
        maximum: usize,
    },
    /// Input contains bytes after one complete message.
    TrailingBytes(usize),
    /// A length-prefixed string (client or source name) is not valid UTF-8.
    InvalidUtf8,
    /// One named field violates the supported protocol contract.
    InvalidField(&'static str),
}

impl fmt::Display for DecodeError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Truncated { needed, available } => {
                write!(formatter, "input needs {needed} bytes but has {available}")
            }
            Self::InvalidMagic => formatter.write_str("invalid SnailXR protocol magic"),
            Self::UnsupportedMajor(major) => {
                write!(formatter, "unsupported protocol major {major}")
            }
            Self::UnsupportedMinor(minor) => {
                write!(formatter, "unsupported protocol minor {minor}")
            }
            Self::InvalidHeaderFlags(flags) => {
                write!(formatter, "invalid header flags {flags:#04x}")
            }
            Self::InvalidReservedBytes => formatter.write_str("reserved header bytes must be zero"),
            Self::UnknownMessageType(value) => write!(formatter, "unknown message type {value}"),
            Self::PayloadTooLarge { declared, maximum } => write!(
                formatter,
                "declared payload {declared} exceeds maximum {maximum}"
            ),
            Self::TrailingBytes(count) => write!(formatter, "{count} trailing bytes after message"),
            Self::InvalidUtf8 => formatter.write_str("text field is not valid UTF-8"),
            Self::InvalidField(field) => write!(formatter, "invalid protocol field: {field}"),
        }
    }
}

impl std::error::Error for DecodeError {}

/// Encodes one complete SnailXR message into `output` without allocating.
///
/// The returned value is the number of initialized bytes. The function either
/// validates the complete message and its size first or returns an error.
pub fn encode_message(envelope: &Envelope<'_>, output: &mut [u8]) -> Result<usize, EncodeError> {
    if envelope.version.major != PROTOCOL_MAJOR
        || envelope.version.minor < MIN_PROTOCOL_MINOR
        || envelope.version.minor > PROTOCOL_MINOR
    {
        return Err(EncodeError::UnsupportedVersion(envelope.version));
    }

    let (message_type, payload_len) = validate_message(envelope)?;
    if envelope.version.minor < message_type.introduced_minor() {
        return Err(EncodeError::UnsupportedVersion(envelope.version));
    }
    let total_len = HEADER_LEN + payload_len;
    if output.len() < total_len {
        return Err(EncodeError::BufferTooSmall {
            needed: total_len,
            available: output.len(),
        });
    }

    let (header, body_and_rest) = output.split_at_mut(HEADER_LEN);
    let body = &mut body_and_rest[..payload_len];
    write_header(header, envelope, message_type, payload_len);
    let mut writer = Writer::new(body);
    write_message(&mut writer, &envelope.message, envelope.version);
    debug_assert_eq!(writer.position(), payload_len);

    Ok(total_len)
}

/// Validates and serializes one [`FrameMetadata`] into exactly [`FRAME_METADATA_LEN`] bytes.
pub fn encode_frame_metadata(
    metadata: FrameMetadata,
    output: &mut [u8],
) -> Result<(), EncodeError> {
    if output.len() < FRAME_METADATA_LEN {
        return Err(EncodeError::BufferTooSmall {
            needed: FRAME_METADATA_LEN,
            available: output.len(),
        });
    }
    validate_frame_metadata(metadata)?;
    let mut writer = Writer::new(&mut output[..FRAME_METADATA_LEN]);
    write_frame_metadata(&mut writer, metadata);
    debug_assert_eq!(writer.position(), FRAME_METADATA_LEN);
    Ok(())
}

/// Validates and decodes one [`FrameMetadata`] from an exact [`FRAME_METADATA_LEN`]-byte slice.
pub fn decode_frame_metadata(input: &[u8]) -> Result<FrameMetadata, DecodeError> {
    if input.len() < FRAME_METADATA_LEN {
        return Err(DecodeError::Truncated {
            needed: FRAME_METADATA_LEN,
            available: input.len(),
        });
    }
    if input.len() > FRAME_METADATA_LEN {
        return Err(DecodeError::TrailingBytes(input.len() - FRAME_METADATA_LEN));
    }
    let mut reader = Reader::new(input);
    let metadata = read_frame_metadata(&mut reader)?;
    debug_assert_eq!(reader.remaining(), 0);
    Ok(metadata)
}

/// Decodes exactly one complete SnailXR message.
///
/// Strings and video data borrow `input`; decoding performs no heap allocation.
pub fn decode_message(input: &[u8]) -> Result<Envelope<'_>, DecodeError> {
    let (message, consumed) = decode_message_prefix(input)?;
    if consumed != input.len() {
        return Err(DecodeError::TrailingBytes(input.len() - consumed));
    }
    Ok(message)
}

/// Decodes the first length-delimited message and reports consumed bytes.
///
/// This supports reliable byte streams where several messages may be coalesced.
pub fn decode_message_prefix(input: &[u8]) -> Result<(Envelope<'_>, usize), DecodeError> {
    if input.len() < HEADER_LEN {
        return Err(DecodeError::Truncated {
            needed: HEADER_LEN,
            available: input.len(),
        });
    }

    let mut header = Reader::new(&input[..HEADER_LEN]);
    let magic = header.read_array::<4>()?;
    if magic != PROTOCOL_MAGIC {
        return Err(DecodeError::InvalidMagic);
    }

    let version = ProtocolVersion::new(header.read_u16()?, header.read_u16()?);
    if version.major != PROTOCOL_MAJOR {
        return Err(DecodeError::UnsupportedMajor(version.major));
    }
    if version.minor < MIN_PROTOCOL_MINOR {
        return Err(DecodeError::UnsupportedMinor(version.minor));
    }

    let raw_message_type = header.read_u8()?;
    let message_type = MessageType::from_wire(raw_message_type)
        .ok_or(DecodeError::UnknownMessageType(raw_message_type))?;
    if version.minor < message_type.introduced_minor() {
        return Err(DecodeError::UnsupportedMinor(version.minor));
    }
    let flags = header.read_u8()?;
    if flags & !KNOWN_HEADER_FLAGS != 0 {
        return Err(DecodeError::InvalidHeaderFlags(flags));
    }
    let requires_known_suffix = message_requires_known_suffix(message_type, version);
    if flags & FLAG_REQUIRES_NEWER_MINOR != 0 {
        if version.minor > PROTOCOL_MINOR {
            return Err(DecodeError::UnsupportedMinor(version.minor));
        }
        if !requires_known_suffix {
            return Err(DecodeError::InvalidHeaderFlags(flags));
        }
    } else if requires_known_suffix {
        return Err(DecodeError::InvalidHeaderFlags(flags));
    }
    if header.read_u16()? != 0 {
        return Err(DecodeError::InvalidReservedBytes);
    }

    let payload_len = usize::try_from(header.read_u32()?)
        .map_err(|_| DecodeError::InvalidField("payload_len"))?;
    let maximum = message_type.maximum_payload_len();
    if payload_len > maximum {
        return Err(DecodeError::PayloadTooLarge {
            declared: payload_len,
            maximum,
        });
    }
    let session_id = SessionId::new(header.read_u128()?);

    let total_len = HEADER_LEN
        .checked_add(payload_len)
        .ok_or(DecodeError::InvalidField("payload_len"))?;
    if input.len() < total_len {
        return Err(DecodeError::Truncated {
            needed: total_len,
            available: input.len(),
        });
    }

    let mut payload = Reader::new(&input[HEADER_LEN..total_len]);
    let message = read_message(&mut payload, message_type, version)?;
    validate_decoded_session(session_id, &message)?;

    if payload.remaining() != 0 && version.minor <= PROTOCOL_MINOR {
        return Err(DecodeError::TrailingBytes(payload.remaining()));
    }

    Ok((
        Envelope {
            version,
            session_id,
            message,
        },
        total_len,
    ))
}

fn validate_message(envelope: &Envelope<'_>) -> Result<(MessageType, usize), EncodeError> {
    validate_encode_session(envelope.session_id, &envelope.message)?;

    let result = match &envelope.message {
        Message::ClientHello(message) => {
            if message.version != envelope.version {
                return Err(EncodeError::InvalidField("client_hello.version"));
            }
            let name_len = message.client_name.len();
            if name_len == 0 || name_len > MAX_CLIENT_NAME_BYTES {
                return Err(EncodeError::InvalidField("client_hello.client_name"));
            }
            validate_capabilities(message.capabilities, envelope.version)?;
            (
                MessageType::ClientHello,
                4 + 4 + 1 + name_len + CAPABILITIES_LEN,
            )
        }
        Message::ServerHello(message) => {
            if message.accepted_version != envelope.version {
                return Err(EncodeError::InvalidField("server_hello.accepted_version"));
            }
            if message.session_id != envelope.session_id {
                return Err(EncodeError::InvalidField("server_hello.session_id"));
            }
            validate_capabilities(message.capabilities, envelope.version)?;
            (MessageType::ServerHello, 4 + 4 + 16 + CAPABILITIES_LEN)
        }
        Message::Heartbeat(message) => {
            validate_timestamp(message.local_time, None, "heartbeat.local_time")?;
            (MessageType::Heartbeat, 4 + TIMESTAMP_LEN)
        }
        Message::ClockSyncRequest(message) => {
            validate_timestamp(
                message.t1,
                Some(ClockDomain::Headset),
                "clock_sync_request.t1",
            )?;
            (MessageType::ClockSyncRequest, 4 + TIMESTAMP_LEN)
        }
        Message::ClockSyncResponse(message) => {
            validate_clock_sync_response(message)?;
            (MessageType::ClockSyncResponse, 4 + 3 * TIMESTAMP_LEN)
        }
        Message::ClockSyncComplete(message) => {
            validate_clock_sync_complete(message)?;
            (MessageType::ClockSyncComplete, 4 + 4 * TIMESTAMP_LEN)
        }
        Message::Tracking(message) => {
            validate_tracking(message, envelope.version)?;
            let controller_count = message.controllers.iter().flatten().count();
            (
                MessageType::Tracking,
                4 + 3 * TIMESTAMP_LEN
                    + TRACKED_POSE_LEN
                    + 1
                    + controller_count * CONTROLLER_LEN
                    + usize::from(envelope.version.minor >= TRACKING_GENERATION_MINOR) * 4,
            )
        }
        Message::Disconnect(_) => (MessageType::Disconnect, 5),
        Message::StreamStart(message) => {
            if message.config_revision == 0 {
                return Err(EncodeError::InvalidField("stream_start.config_revision"));
            }
            validate_stream_configuration(message.configuration)?;
            let has_content = envelope.version.minor >= SETTINGS_DESKTOP_MINOR;
            match message.content {
                StreamContent::Immersive => {}
                StreamContent::Desktop { source_id } if has_content && source_id != 0 => {}
                StreamContent::Desktop { .. } => {
                    return Err(EncodeError::InvalidField("stream_start.content"));
                }
            }
            (
                MessageType::StreamStart,
                STREAM_START_LEGACY_LEN + usize::from(has_content) * STREAM_CONTENT_LEN,
            )
        }
        Message::StreamReady(message) => {
            if message.config_revision == 0 {
                return Err(EncodeError::InvalidField("stream_ready.config_revision"));
            }
            (MessageType::StreamReady, 12)
        }
        Message::Video(message) => {
            validate_video(message)?;
            (
                MessageType::Video,
                VIDEO_FIXED_PAYLOAD_LEN + message.payload.len(),
            )
        }
        Message::KeyframeRequest(_) => (MessageType::KeyframeRequest, 17),
        Message::VideoFeedback(message) => {
            validate_video_feedback(*message)?;
            (MessageType::VideoFeedback, VIDEO_FEEDBACK_PAYLOAD_LEN)
        }
        Message::StreamStop(_) => (MessageType::StreamStop, 9),
        Message::HapticFeedback(message) => {
            validate_haptic_feedback(*message)?;
            (MessageType::HapticFeedback, HAPTIC_FEEDBACK_PAYLOAD_LEN)
        }
        Message::ClientTelemetry(message) => {
            validate_client_telemetry(*message)?;
            (MessageType::ClientTelemetry, CLIENT_TELEMETRY_PAYLOAD_LEN)
        }
        Message::VideoShard(message) => {
            validate_video_shard(message, envelope.version)?;
            (
                MessageType::VideoShard,
                VIDEO_SHARD_FIXED_PAYLOAD_LEN + message.payload.len(),
            )
        }
        Message::SettingsQuery(_)
        | Message::SettingsSnapshot(_)
        | Message::SettingsUpdate(_)
        | Message::SettingsResult(_)
        | Message::SourceList(_)
        | Message::SourceSelect(_)
        | Message::PointerMotion(_)
        | Message::PointerButton(_)
        | Message::PointerScroll(_)
        | Message::PairingChallenge(_)
        | Message::PairingResponse(_) => (
            MessageType::of(&envelope.message),
            codec_v07::payload_len(&envelope.message)?,
        ),
        Message::MotionFieldChunk(_) | Message::SswTelemetry(_) => (
            MessageType::of(&envelope.message),
            codec_v08::payload_len(&envelope.message)?,
        ),
        Message::AudioPacket(_) | Message::DesktopOverlay(_) => (
            MessageType::of(&envelope.message),
            codec_v09::payload_len(&envelope.message)?,
        ),
        Message::DesktopLayerStream(_) => (
            MessageType::of(&envelope.message),
            codec_v10::payload_len(&envelope.message)?,
        ),
        Message::KeyEvent(_) => (
            MessageType::of(&envelope.message),
            codec_v11::payload_len(&envelope.message)?,
        ),
        Message::ClipCommand(_) | Message::StreamersStatus(_) => (
            MessageType::of(&envelope.message),
            codec_v12::payload_len(&envelope.message)?,
        ),
    };

    debug_assert!(result.1 <= result.0.maximum_payload_len());
    Ok(result)
}

fn validate_encode_session(
    session_id: SessionId,
    message: &Message<'_>,
) -> Result<(), EncodeError> {
    let is_zero = session_id.get() == 0;
    if matches!(message, Message::ClientHello(_)) != is_zero {
        return Err(EncodeError::InvalidSession);
    }
    Ok(())
}

fn validate_decoded_session(
    session_id: SessionId,
    message: &Message<'_>,
) -> Result<(), DecodeError> {
    let is_zero = session_id.get() == 0;
    if matches!(message, Message::ClientHello(_)) != is_zero {
        return Err(DecodeError::InvalidField("session_id"));
    }
    if let Message::ServerHello(server) = message {
        if server.session_id != session_id {
            return Err(DecodeError::InvalidField("server_hello.session_id"));
        }
    }
    Ok(())
}

fn validate_capabilities(
    capabilities: EndpointCapabilities,
    version: ProtocolVersion,
) -> Result<(), EncodeError> {
    if capabilities.codecs == CodecSet::EMPTY
        && (version.minor < TRACKING_GENERATION_MINOR
            || capabilities.features == CapabilityFlags::NONE)
    {
        return Err(EncodeError::InvalidField("capabilities.codecs"));
    }
    Ok(())
}

fn validate_timestamp(
    timestamp: TimestampNs,
    expected_domain: Option<ClockDomain>,
    field: &'static str,
) -> Result<(), EncodeError> {
    if expected_domain.is_some_and(|domain| domain != timestamp.domain()) {
        return Err(EncodeError::InvalidField(field));
    }
    Ok(())
}

fn validate_clock_sync_response(message: &ClockSyncResponse) -> Result<(), EncodeError> {
    validate_timestamp(
        message.t1,
        Some(ClockDomain::Headset),
        "clock_sync_response.t1",
    )?;
    validate_timestamp(message.t2, Some(ClockDomain::Pc), "clock_sync_response.t2")?;
    validate_timestamp(message.t3, Some(ClockDomain::Pc), "clock_sync_response.t3")?;
    if message.t3 < message.t2 {
        return Err(EncodeError::InvalidField("clock_sync_response.t3"));
    }
    Ok(())
}

fn validate_clock_sync_complete(message: &ClockSyncComplete) -> Result<(), EncodeError> {
    validate_clock_sync_response(&ClockSyncResponse {
        sequence: message.sequence,
        t1: message.t1,
        t2: message.t2,
        t3: message.t3,
    })?;
    validate_timestamp(
        message.t4,
        Some(ClockDomain::Headset),
        "clock_sync_complete.t4",
    )?;
    if message.t4 < message.t1 {
        return Err(EncodeError::InvalidField("clock_sync_complete.t4"));
    }
    Ok(())
}

fn validate_tracking(
    message: &TrackingPacket,
    version: ProtocolVersion,
) -> Result<(), EncodeError> {
    validate_timestamp(
        message.observed_time,
        Some(ClockDomain::Headset),
        "tracking.observed_time",
    )?;
    validate_timestamp(
        message.pose_time,
        Some(ClockDomain::Headset),
        "tracking.pose_time",
    )?;
    validate_timestamp(
        message.target_display_time,
        Some(ClockDomain::Headset),
        "tracking.target_display_time",
    )?;
    if message.target_display_time < message.pose_time {
        return Err(EncodeError::InvalidField("tracking.target_display_time"));
    }
    match (
        version.minor >= TRACKING_GENERATION_MINOR,
        message.reference_space_generation,
    ) {
        (true, Some(generation)) if generation != 0 => {}
        (true, _) | (false, Some(_)) => {
            return Err(EncodeError::InvalidField(
                "tracking.reference_space_generation",
            ));
        }
        (false, None) => {}
    }
    validate_tracked_pose(message.head, version, "tracking.head")?;

    let mut first_id = None;
    for controller in message.controllers.iter().flatten() {
        validate_controller(*controller, version)?;
        if first_id == Some(controller.controller_id) {
            return Err(EncodeError::InvalidField("tracking.controllers"));
        }
        first_id = Some(controller.controller_id);
    }
    Ok(())
}

fn validate_tracked_pose(
    value: TrackedPose,
    version: ProtocolVersion,
    field: &'static str,
) -> Result<(), EncodeError> {
    if !value.pose.is_finite() {
        return Err(EncodeError::InvalidField(field));
    }
    if !pose_flags_valid_for_version(value.flags, version) {
        return Err(EncodeError::InvalidField(field));
    }
    if value.flags.contains(PoseFlags::ORIENTATION_VALID)
        && !value.pose.has_normalized_orientation(ORIENTATION_TOLERANCE)
    {
        return Err(EncodeError::InvalidField(field));
    }
    Ok(())
}

fn validate_controller(
    value: ControllerState,
    version: ProtocolVersion,
) -> Result<(), EncodeError> {
    validate_tracked_pose(value.tracked_pose, version, "tracking.controller.pose")?;
    if !in_unit_range(value.trigger) || !in_unit_range(value.grip) {
        return Err(EncodeError::InvalidField("tracking.controller.analog"));
    }
    if !value.thumbstick.iter().copied().all(in_signed_unit_range) {
        return Err(EncodeError::InvalidField("tracking.controller.thumbstick"));
    }
    Ok(())
}

fn in_unit_range(value: f32) -> bool {
    value.is_finite() && (0.0..=1.0).contains(&value)
}

fn in_signed_unit_range(value: f32) -> bool {
    value.is_finite() && (-1.0..=1.0).contains(&value)
}

fn validate_stream_configuration(
    configuration: StreamProtocolConfiguration,
) -> Result<(), EncodeError> {
    let stream = configuration.stream;
    match configuration.view_layout {
        ViewLayout::StereoSideBySide if !stream.width_pixels().is_multiple_of(2) => {
            Err(EncodeError::InvalidField("stream_configuration.width"))
        }
        ViewLayout::StereoTopBottom if !stream.height_pixels().is_multiple_of(2) => {
            Err(EncodeError::InvalidField("stream_configuration.height"))
        }
        _ => Ok(()),
    }
}

fn validate_video(message: &VideoPacket<'_>) -> Result<(), EncodeError> {
    if message.payload.is_empty() || message.payload.len() > MAX_VIDEO_DATA_BYTES {
        return Err(EncodeError::InvalidField("video.payload"));
    }
    if message.packet_count == 0
        || message.packet_count > MAX_VIDEO_PACKETS_PER_FRAME
        || message.packet_index >= message.packet_count
    {
        return Err(EncodeError::InvalidField("video.packet_index_or_count"));
    }
    if message.encoded_frame_len == 0 || message.encoded_frame_len > MAX_ENCODED_FRAME_BYTES {
        return Err(EncodeError::InvalidField("video.encoded_frame_len"));
    }
    let payload_len = u32::try_from(message.payload.len())
        .map_err(|_| EncodeError::InvalidField("video.payload"))?;
    let fragment_end = message
        .fragment_offset
        .checked_add(payload_len)
        .ok_or(EncodeError::InvalidField("video.fragment_offset"))?;
    if fragment_end > message.encoded_frame_len {
        return Err(EncodeError::InvalidField("video.fragment_offset"));
    }
    validate_frame_metadata(message.metadata)
}

fn validate_video_shard_fields(
    message: &VideoShardPacket<'_>,
    version: ProtocolVersion,
) -> Result<(), &'static str> {
    if message.config_revision == 0 {
        return Err("video_shard.config_revision");
    }
    if message.target_display_time.domain() != ClockDomain::Headset {
        return Err("video_shard.target_display_time");
    }
    let shard_bytes = usize::from(message.shard_bytes);
    if shard_bytes == 0 || shard_bytes > MAX_VIDEO_SHARD_BYTES {
        return Err("video_shard.shard_bytes");
    }
    let max_total = u32::try_from(FRAME_METADATA_LEN).unwrap_or(0) + MAX_ENCODED_FRAME_BYTES;
    if message.payload_total_len <= FRAME_METADATA_LEN as u32
        || message.payload_total_len > max_total
    {
        return Err("video_shard.payload_total_len");
    }
    let expected_data_shards = message
        .payload_total_len
        .div_ceil(u32::from(message.shard_bytes));
    if message.data_shards == 0 || u32::from(message.data_shards) != expected_data_shards {
        return Err("video_shard.data_shards");
    }
    let Some(total_shards) = message.data_shards.checked_add(message.parity_shards) else {
        return Err("video_shard.shard_count");
    };
    if total_shards > MAX_VIDEO_SHARDS_PER_FRAME || message.shard_index >= total_shards {
        return Err("video_shard.shard_index");
    }
    if message.parity_shards == 0 {
        if message.group_size != 0 {
            return Err("video_shard.group_size");
        }
    } else {
        if message.parity_shards > message.data_shards
            || message.parity_shards > crate::fec::MAX_PARITY_SHARDS_PER_FRAME
        {
            return Err("video_shard.parity_shards");
        }
        let interleaved_group_size =
            crate::fec::max_group_size(message.data_shards, message.parity_shards);
        // v0.5 carried two incompatible grouping rules under the same minor:
        // contiguous (`parity = ceil(K / group_size)`) before `df79507` and
        // interleaved afterwards. Accept either shape so v0.5 data shards from
        // any sender survive; v0.5 receivers ignore parity (RFC-0006).
        let legacy_contiguous = version.minor < INTERLEAVED_FEC_MINOR
            && message.group_size != 0
            && message.data_shards.div_ceil(u16::from(message.group_size)) == message.parity_shards;
        if message.group_size != interleaved_group_size && !legacy_contiguous {
            return Err("video_shard.group_size");
        }
    }
    let expected_len = if message.is_parity() || message.shard_index + 1 < message.data_shards {
        shard_bytes
    } else {
        let prefix = usize::from(message.shard_index) * shard_bytes;
        usize::try_from(message.payload_total_len)
            .map_err(|_| "video_shard.payload_total_len")?
            .checked_sub(prefix)
            .ok_or("video_shard.shard_index")?
    };
    if message.payload.is_empty()
        || message.payload.len() > MAX_VIDEO_SHARD_BYTES
        || message.payload.len() != expected_len
    {
        return Err("video_shard.payload");
    }
    Ok(())
}

fn validate_video_shard(
    message: &VideoShardPacket<'_>,
    version: ProtocolVersion,
) -> Result<(), EncodeError> {
    validate_video_shard_fields(message, version).map_err(EncodeError::InvalidField)
}

fn validate_frame_metadata(metadata: FrameMetadata) -> Result<(), EncodeError> {
    if metadata.config_revision == 0 {
        return Err(EncodeError::InvalidField("video.config_revision"));
    }
    validate_timestamp(
        metadata.source_time,
        Some(ClockDomain::Pc),
        "video.source_time",
    )?;
    validate_timestamp(
        metadata.target_display_time,
        Some(ClockDomain::Headset),
        "video.target_display_time",
    )?;
    validate_timestamp(
        metadata.render_pose_time,
        Some(ClockDomain::Headset),
        "video.render_pose_time",
    )?;
    if metadata.target_display_time < metadata.render_pose_time {
        return Err(EncodeError::InvalidField("video.target_display_time"));
    }
    if !metadata.render_pose.is_finite()
        || !metadata
            .render_pose
            .has_normalized_orientation(ORIENTATION_TOLERANCE)
    {
        return Err(EncodeError::InvalidField("video.render_pose"));
    }
    Ok(())
}

fn validate_video_feedback(message: VideoFeedback) -> Result<(), EncodeError> {
    validate_timestamp(
        message.observed_time,
        Some(ClockDomain::Headset),
        "video_feedback.observed_time",
    )?;
    if message.packet_shortfall > message.expected_packets {
        return Err(EncodeError::InvalidField("video_feedback.packet_shortfall"));
    }
    Ok(())
}

fn validate_haptic_feedback(message: HapticFeedback) -> Result<(), EncodeError> {
    if !message.frequency_hz.is_finite() || message.frequency_hz < 0.0 {
        return Err(EncodeError::InvalidField("haptic_feedback.frequency_hz"));
    }
    if !in_unit_range(message.amplitude) {
        return Err(EncodeError::InvalidField("haptic_feedback.amplitude"));
    }
    Ok(())
}

fn validate_telemetry_quantiles(q: TelemetryQuantiles) -> Result<(), EncodeError> {
    if q.total_observations == 0 {
        if q.retained_observations != 0
            || q.minimum_ns != 0
            || q.p50_ns != 0
            || q.p95_ns != 0
            || q.maximum_ns != 0
        {
            return Err(EncodeError::InvalidField("client_telemetry.quantiles"));
        }
        return Ok(());
    }
    if q.retained_observations == 0
        || q.minimum_ns > q.p50_ns
        || q.p50_ns > q.p95_ns
        || q.p95_ns > q.maximum_ns
    {
        return Err(EncodeError::InvalidField("client_telemetry.quantiles"));
    }
    Ok(())
}

fn validate_client_telemetry(message: ClientTelemetry) -> Result<(), EncodeError> {
    validate_timestamp(
        message.observed_time,
        Some(ClockDomain::Headset),
        "client_telemetry.observed_time",
    )?;
    for q in [
        message.reassembly,
        message.decode,
        message.ahb_convert,
        message.pose_age_at_present,
        message.source_mapped_to_present,
        message.lan_source_to_receive,
    ] {
        validate_telemetry_quantiles(q)?;
    }
    Ok(())
}

fn write_header(
    header: &mut [u8],
    envelope: &Envelope<'_>,
    message_type: MessageType,
    payload_len: usize,
) {
    let mut writer = Writer::new(header);
    writer.write_bytes(&PROTOCOL_MAGIC);
    writer.write_u16(envelope.version.major);
    writer.write_u16(envelope.version.minor);
    writer.write_u8(message_type as u8);
    writer.write_u8(
        u8::from(message_requires_known_suffix(
            message_type,
            envelope.version,
        )) * FLAG_REQUIRES_NEWER_MINOR,
    );
    writer.write_u16(0);
    writer.write_u32(u32::try_from(payload_len).expect("protocol payload limits fit in u32"));
    writer.write_u128(envelope.session_id.get());
}

fn write_message(writer: &mut Writer<'_>, message: &Message<'_>, version: ProtocolVersion) {
    match message {
        Message::ClientHello(value) => {
            writer.write_u32(value.sequence.get());
            writer.write_u16(value.version.major);
            writer.write_u16(value.version.minor);
            writer.write_u8(
                u8::try_from(value.client_name.len()).expect("validated client name fits in u8"),
            );
            writer.write_bytes(value.client_name.as_bytes());
            write_capabilities(writer, value.capabilities);
        }
        Message::ServerHello(value) => {
            writer.write_u32(value.sequence.get());
            writer.write_u16(value.accepted_version.major);
            writer.write_u16(value.accepted_version.minor);
            writer.write_u128(value.session_id.get());
            write_capabilities(writer, value.capabilities);
        }
        Message::Heartbeat(value) => {
            writer.write_u32(value.sequence.get());
            write_timestamp(writer, value.local_time);
        }
        Message::ClockSyncRequest(value) => {
            writer.write_u32(value.sequence.get());
            write_timestamp(writer, value.t1);
        }
        Message::ClockSyncResponse(value) => {
            writer.write_u32(value.sequence.get());
            write_timestamp(writer, value.t1);
            write_timestamp(writer, value.t2);
            write_timestamp(writer, value.t3);
        }
        Message::ClockSyncComplete(value) => {
            writer.write_u32(value.sequence.get());
            write_timestamp(writer, value.t1);
            write_timestamp(writer, value.t2);
            write_timestamp(writer, value.t3);
            write_timestamp(writer, value.t4);
        }
        Message::Tracking(value) => write_tracking(writer, value, version),
        Message::Disconnect(value) => {
            writer.write_u32(value.sequence.get());
            writer.write_u8(value.reason as u8);
        }
        Message::StreamStart(value) => {
            writer.write_u32(value.sequence.get());
            writer.write_u32(value.stream_id.get());
            writer.write_u32(value.config_revision);
            writer.write_u64(value.initial_frame_id.get());
            write_stream_configuration(writer, value.configuration);
            if version.minor >= SETTINGS_DESKTOP_MINOR {
                let (content, source_id) = match value.content {
                    StreamContent::Immersive => (0, 0),
                    StreamContent::Desktop { source_id } => (1, source_id),
                };
                writer.write_u8(content);
                writer.write_u32(source_id);
            }
        }
        Message::StreamReady(value) => {
            writer.write_u32(value.sequence.get());
            writer.write_u32(value.stream_id.get());
            writer.write_u32(value.config_revision);
        }
        Message::Video(value) => write_video(writer, value),
        Message::KeyframeRequest(value) => {
            writer.write_u32(value.sequence.get());
            writer.write_u32(value.stream_id.get());
            writer.write_u8(value.reason as u8);
            writer.write_u64(value.last_good_frame.get());
        }
        Message::VideoFeedback(value) => {
            writer.write_u32(value.sequence.get());
            writer.write_u32(value.stream_id.get());
            write_timestamp(writer, value.observed_time);
            writer.write_u64(value.expected_packets);
            writer.write_u64(value.received_packets);
            writer.write_u64(value.packet_shortfall);
            writer.write_u32(value.duplicate_packets);
            writer.write_u32(value.reordered_packets);
            writer.write_u64(value.completed_frames);
            writer.write_u64(value.dropped_frames);
            writer.write_u32(value.maximum_sequence_gap);
        }
        Message::StreamStop(value) => {
            writer.write_u32(value.sequence.get());
            writer.write_u32(value.stream_id.get());
            writer.write_u8(value.reason as u8);
        }
        Message::HapticFeedback(value) => {
            writer.write_u32(value.sequence.get());
            writer.write_u16(value.controller_id.get());
            writer.write_u64(value.duration_ns);
            writer.write_f32(value.frequency_hz);
            writer.write_f32(value.amplitude);
        }
        Message::ClientTelemetry(value) => {
            writer.write_u32(value.sequence.get());
            writer.write_u32(value.stream_id.get());
            write_timestamp(writer, value.observed_time);
            writer.write_u64(value.rtt_ns);
            writer.write_u64(value.clock_uncertainty_ns);
            writer.write_u64(value.presentation_late_drops);
            for q in [
                value.reassembly,
                value.decode,
                value.ahb_convert,
                value.pose_age_at_present,
                value.source_mapped_to_present,
                value.lan_source_to_receive,
            ] {
                write_telemetry_quantiles(writer, q);
            }
        }
        Message::VideoShard(value) => write_video_shard(writer, value),
        Message::SettingsQuery(_)
        | Message::SettingsSnapshot(_)
        | Message::SettingsUpdate(_)
        | Message::SettingsResult(_)
        | Message::SourceList(_)
        | Message::SourceSelect(_)
        | Message::PointerMotion(_)
        | Message::PointerButton(_)
        | Message::PointerScroll(_)
        | Message::PairingChallenge(_)
        | Message::PairingResponse(_) => codec_v07::write(writer, message),
        Message::MotionFieldChunk(_) | Message::SswTelemetry(_) => {
            codec_v08::write(writer, message);
        }
        Message::AudioPacket(_) | Message::DesktopOverlay(_) => {
            codec_v09::write(writer, message);
        }
        Message::DesktopLayerStream(_) => codec_v10::write(writer, message),
        Message::KeyEvent(_) => codec_v11::write(writer, message),
        Message::ClipCommand(_) | Message::StreamersStatus(_) => codec_v12::write(writer, message),
    }
}

fn write_video_shard(writer: &mut Writer<'_>, value: &VideoShardPacket<'_>) {
    writer.write_u32(value.sequence.get());
    writer.write_u32(value.stream_id.get());
    writer.write_u64(value.frame_id.get());
    writer.write_u32(value.config_revision);
    write_timestamp(writer, value.target_display_time);
    writer.write_u16(value.flags.bits());
    writer.write_u32(value.payload_total_len);
    writer.write_u16(value.shard_bytes);
    writer.write_u16(value.data_shards);
    writer.write_u16(value.parity_shards);
    writer.write_u8(value.group_size);
    writer.write_u16(value.shard_index);
    writer.write_u16(u16::try_from(value.payload.len()).expect("shard payload fits in u16"));
    writer.write_bytes(value.payload);
}

fn write_telemetry_quantiles(writer: &mut Writer<'_>, q: TelemetryQuantiles) {
    writer.write_u64(q.total_observations);
    writer.write_u16(q.retained_observations);
    writer.write_u64(q.minimum_ns as u64);
    writer.write_u64(q.p50_ns as u64);
    writer.write_u64(q.p95_ns as u64);
    writer.write_u64(q.maximum_ns as u64);
}

fn write_capabilities(writer: &mut Writer<'_>, value: EndpointCapabilities) {
    writer.write_u32(value.limits.max_width_pixels());
    writer.write_u32(value.limits.max_height_pixels());
    writer.write_u32(value.limits.max_refresh_rate_millihz());
    writer.write_u64(value.limits.max_bitrate_bps());
    writer.write_u64(value.codecs.bits());
    writer.write_u64(value.features.bits());
}

fn write_timestamp(writer: &mut Writer<'_>, value: TimestampNs) {
    writer.write_u8(value.domain() as u8);
    writer.write_u64(value.as_nanos());
}

fn write_pose(writer: &mut Writer<'_>, value: Pose) {
    for component in value
        .position
        .into_iter()
        .chain(value.orientation)
        .chain(value.linear_velocity)
        .chain(value.angular_velocity)
    {
        writer.write_f32(component);
    }
}

fn write_tracked_pose(writer: &mut Writer<'_>, value: TrackedPose) {
    write_pose(writer, value.pose);
    writer.write_u16(value.flags.bits());
}

fn write_controller(writer: &mut Writer<'_>, value: ControllerState) {
    writer.write_u16(value.controller_id.get());
    write_tracked_pose(writer, value.tracked_pose);
    writer.write_u32(value.buttons);
    writer.write_f32(value.trigger);
    writer.write_f32(value.grip);
    writer.write_f32(value.thumbstick[0]);
    writer.write_f32(value.thumbstick[1]);
}

fn write_tracking(writer: &mut Writer<'_>, value: &TrackingPacket, version: ProtocolVersion) {
    writer.write_u32(value.sequence.get());
    write_timestamp(writer, value.observed_time);
    write_timestamp(writer, value.pose_time);
    write_timestamp(writer, value.target_display_time);
    write_tracked_pose(writer, value.head);
    let presence =
        u8::from(value.controllers[0].is_some()) | (u8::from(value.controllers[1].is_some()) << 1);
    writer.write_u8(presence);
    for controller in value.controllers.iter().flatten() {
        write_controller(writer, *controller);
    }
    if version.minor >= TRACKING_GENERATION_MINOR {
        writer.write_u32(
            value
                .reference_space_generation
                .expect("v0.4 tracking generation was validated"),
        );
    }
}

fn write_stream_configuration(writer: &mut Writer<'_>, value: StreamProtocolConfiguration) {
    writer.write_u8(value.codec.get());
    writer.write_u8(value.view_layout as u8);
    writer.write_u32(value.stream.width_pixels());
    writer.write_u32(value.stream.height_pixels());
    writer.write_u32(value.stream.refresh_rate_millihz());
    writer.write_u64(value.stream.bitrate_bps());
}

fn write_frame_metadata(writer: &mut Writer<'_>, value: FrameMetadata) {
    writer.write_u64(value.frame_id.get());
    writer.write_u32(value.config_revision);
    write_timestamp(writer, value.source_time);
    write_timestamp(writer, value.target_display_time);
    write_timestamp(writer, value.render_pose_time);
    write_pose(writer, value.render_pose);
    writer.write_u32(value.reference_space_generation);
    writer.write_u16(value.flags.bits());
}

fn write_video(writer: &mut Writer<'_>, value: &VideoPacket<'_>) {
    writer.write_u32(value.sequence.get());
    writer.write_u32(value.stream_id.get());
    write_frame_metadata(writer, value.metadata);
    writer.write_u16(value.packet_index);
    writer.write_u16(value.packet_count);
    writer.write_u32(value.fragment_offset);
    writer.write_u32(value.encoded_frame_len);
    writer.write_u16(u16::try_from(value.payload.len()).expect("video payload limit fits in u16"));
    writer.write_bytes(value.payload);
}

fn read_message<'a>(
    reader: &mut Reader<'a>,
    message_type: MessageType,
    envelope_version: ProtocolVersion,
) -> Result<Message<'a>, DecodeError> {
    match message_type {
        MessageType::ClientHello => {
            let sequence = read_sequence(reader)?;
            let version = ProtocolVersion::new(reader.read_u16()?, reader.read_u16()?);
            if version != envelope_version {
                return Err(DecodeError::InvalidField("client_hello.version"));
            }
            let name_len = usize::from(reader.read_u8()?);
            if name_len == 0 || name_len > MAX_CLIENT_NAME_BYTES {
                return Err(DecodeError::InvalidField("client_hello.client_name"));
            }
            let client_name = core::str::from_utf8(reader.read_bytes(name_len)?)
                .map_err(|_| DecodeError::InvalidUtf8)?;
            let capabilities = read_capabilities(reader, envelope_version)?;
            Ok(Message::ClientHello(ClientHello {
                sequence,
                version,
                client_name,
                capabilities,
            }))
        }
        MessageType::ServerHello => {
            let sequence = read_sequence(reader)?;
            let accepted_version = ProtocolVersion::new(reader.read_u16()?, reader.read_u16()?);
            if accepted_version != envelope_version {
                return Err(DecodeError::InvalidField("server_hello.accepted_version"));
            }
            let session_id = SessionId::new(reader.read_u128()?);
            let capabilities = read_capabilities(reader, envelope_version)?;
            Ok(Message::ServerHello(ServerHello {
                sequence,
                accepted_version,
                session_id,
                capabilities,
            }))
        }
        MessageType::Heartbeat => Ok(Message::Heartbeat(Heartbeat {
            sequence: read_sequence(reader)?,
            local_time: read_timestamp(reader)?,
        })),
        MessageType::ClockSyncRequest => {
            let value = ClockSyncRequest {
                sequence: read_sequence(reader)?,
                t1: read_timestamp(reader)?,
            };
            ensure_domain(value.t1, ClockDomain::Headset, "clock_sync_request.t1")?;
            Ok(Message::ClockSyncRequest(value))
        }
        MessageType::ClockSyncResponse => {
            let value = ClockSyncResponse {
                sequence: read_sequence(reader)?,
                t1: read_timestamp(reader)?,
                t2: read_timestamp(reader)?,
                t3: read_timestamp(reader)?,
            };
            ensure_domain(value.t1, ClockDomain::Headset, "clock_sync_response.t1")?;
            ensure_domain(value.t2, ClockDomain::Pc, "clock_sync_response.t2")?;
            ensure_domain(value.t3, ClockDomain::Pc, "clock_sync_response.t3")?;
            if value.t3 < value.t2 {
                return Err(DecodeError::InvalidField("clock_sync_response.t3"));
            }
            Ok(Message::ClockSyncResponse(value))
        }
        MessageType::ClockSyncComplete => {
            let value = ClockSyncComplete {
                sequence: read_sequence(reader)?,
                t1: read_timestamp(reader)?,
                t2: read_timestamp(reader)?,
                t3: read_timestamp(reader)?,
                t4: read_timestamp(reader)?,
            };
            ensure_domain(value.t1, ClockDomain::Headset, "clock_sync_complete.t1")?;
            ensure_domain(value.t2, ClockDomain::Pc, "clock_sync_complete.t2")?;
            ensure_domain(value.t3, ClockDomain::Pc, "clock_sync_complete.t3")?;
            ensure_domain(value.t4, ClockDomain::Headset, "clock_sync_complete.t4")?;
            if value.t3 < value.t2 {
                return Err(DecodeError::InvalidField("clock_sync_complete.t3"));
            }
            if value.t4 < value.t1 {
                return Err(DecodeError::InvalidField("clock_sync_complete.t4"));
            }
            Ok(Message::ClockSyncComplete(value))
        }
        MessageType::Tracking => Ok(Message::Tracking(read_tracking(reader, envelope_version)?)),
        MessageType::Disconnect => Ok(Message::Disconnect(Disconnect {
            sequence: read_sequence(reader)?,
            reason: read_disconnect_reason(reader)?,
        })),
        MessageType::StreamStart => {
            let sequence = read_sequence(reader)?;
            let stream_id = read_stream_id(reader)?;
            let config_revision = reader.read_u32()?;
            if config_revision == 0 {
                return Err(DecodeError::InvalidField("stream_start.config_revision"));
            }
            let initial_frame_id = FrameId::new(reader.read_u64()?);
            let configuration = read_stream_configuration(reader)?;
            let content = if envelope_version.minor >= SETTINGS_DESKTOP_MINOR {
                match (reader.read_u8()?, reader.read_u32()?) {
                    (0, 0) => StreamContent::Immersive,
                    (1, source_id) if source_id != 0 => StreamContent::Desktop { source_id },
                    _ => return Err(DecodeError::InvalidField("stream_start.content")),
                }
            } else {
                StreamContent::Immersive
            };
            Ok(Message::StreamStart(StreamStart {
                sequence,
                stream_id,
                config_revision,
                initial_frame_id,
                configuration,
                content,
            }))
        }
        MessageType::StreamReady => {
            let sequence = read_sequence(reader)?;
            let stream_id = read_stream_id(reader)?;
            let config_revision = reader.read_u32()?;
            if config_revision == 0 {
                return Err(DecodeError::InvalidField("stream_ready.config_revision"));
            }
            Ok(Message::StreamReady(StreamReady {
                sequence,
                stream_id,
                config_revision,
            }))
        }
        MessageType::Video => Ok(Message::Video(read_video(reader)?)),
        MessageType::KeyframeRequest => Ok(Message::KeyframeRequest(KeyframeRequest {
            sequence: read_sequence(reader)?,
            stream_id: read_stream_id(reader)?,
            reason: read_keyframe_reason(reader)?,
            last_good_frame: FrameId::new(reader.read_u64()?),
        })),
        MessageType::VideoFeedback => {
            let value = VideoFeedback {
                sequence: read_sequence(reader)?,
                stream_id: read_stream_id(reader)?,
                observed_time: read_timestamp(reader)?,
                expected_packets: reader.read_u64()?,
                received_packets: reader.read_u64()?,
                packet_shortfall: reader.read_u64()?,
                duplicate_packets: reader.read_u32()?,
                reordered_packets: reader.read_u32()?,
                completed_frames: reader.read_u64()?,
                dropped_frames: reader.read_u64()?,
                maximum_sequence_gap: reader.read_u32()?,
            };
            ensure_domain(
                value.observed_time,
                ClockDomain::Headset,
                "video_feedback.observed_time",
            )?;
            if value.packet_shortfall > value.expected_packets {
                return Err(DecodeError::InvalidField("video_feedback.packet_shortfall"));
            }
            Ok(Message::VideoFeedback(value))
        }
        MessageType::StreamStop => Ok(Message::StreamStop(StreamStop {
            sequence: read_sequence(reader)?,
            stream_id: read_stream_id(reader)?,
            reason: read_stream_stop_reason(reader)?,
        })),
        MessageType::HapticFeedback => {
            let value = HapticFeedback {
                sequence: read_sequence(reader)?,
                controller_id: ControllerId::new(reader.read_u16()?),
                duration_ns: reader.read_u64()?,
                frequency_hz: reader.read_f32()?,
                amplitude: reader.read_f32()?,
            };
            if !value.frequency_hz.is_finite() || value.frequency_hz < 0.0 {
                return Err(DecodeError::InvalidField("haptic_feedback.frequency_hz"));
            }
            if !in_unit_range(value.amplitude) {
                return Err(DecodeError::InvalidField("haptic_feedback.amplitude"));
            }
            Ok(Message::HapticFeedback(value))
        }
        MessageType::ClientTelemetry => {
            let sequence = read_sequence(reader)?;
            let stream_id = read_stream_id(reader)?;
            let observed_time = read_timestamp(reader)?;
            ensure_domain(
                observed_time,
                ClockDomain::Headset,
                "client_telemetry.observed_time",
            )?;
            let rtt_ns = reader.read_u64()?;
            let clock_uncertainty_ns = reader.read_u64()?;
            let presentation_late_drops = reader.read_u64()?;
            let reassembly = read_telemetry_quantiles(reader)?;
            let decode = read_telemetry_quantiles(reader)?;
            let ahb_convert = read_telemetry_quantiles(reader)?;
            let pose_age_at_present = read_telemetry_quantiles(reader)?;
            let source_mapped_to_present = read_telemetry_quantiles(reader)?;
            let lan_source_to_receive = read_telemetry_quantiles(reader)?;
            Ok(Message::ClientTelemetry(ClientTelemetry {
                sequence,
                stream_id,
                observed_time,
                rtt_ns,
                clock_uncertainty_ns,
                presentation_late_drops,
                reassembly,
                decode,
                ahb_convert,
                pose_age_at_present,
                source_mapped_to_present,
                lan_source_to_receive,
            }))
        }
        MessageType::VideoShard => Ok(Message::VideoShard(read_video_shard(
            reader,
            envelope_version,
        )?)),
        MessageType::SettingsQuery
        | MessageType::SettingsSnapshot
        | MessageType::SettingsUpdate
        | MessageType::SettingsResult
        | MessageType::SourceList
        | MessageType::SourceSelect
        | MessageType::PointerMotion
        | MessageType::PointerButton
        | MessageType::PointerScroll
        | MessageType::PairingChallenge
        | MessageType::PairingResponse => codec_v07::read(reader, message_type),
        MessageType::MotionFieldChunk | MessageType::SswTelemetry => {
            codec_v08::read(reader, message_type)
        }
        MessageType::AudioPacket | MessageType::DesktopOverlay => {
            codec_v09::read(reader, message_type)
        }
        MessageType::DesktopLayerStream => codec_v10::read(reader, message_type),
        MessageType::KeyEvent => codec_v11::read(reader, message_type),
        MessageType::ClipCommand | MessageType::StreamersStatus => {
            codec_v12::read(reader, message_type)
        }
    }
}

fn read_video_shard<'a>(
    reader: &mut Reader<'a>,
    version: ProtocolVersion,
) -> Result<VideoShardPacket<'a>, DecodeError> {
    let sequence = read_sequence(reader)?;
    let stream_id = read_stream_id(reader)?;
    let frame_id = FrameId::new(reader.read_u64()?);
    let config_revision = reader.read_u32()?;
    let target_display_time = read_timestamp(reader)?;
    let flags = FrameFlags::from_bits(reader.read_u16()?)
        .ok_or(DecodeError::InvalidField("video_shard.flags"))?;
    let payload_total_len = reader.read_u32()?;
    let shard_bytes = reader.read_u16()?;
    let data_shards = reader.read_u16()?;
    let parity_shards = reader.read_u16()?;
    let group_size = reader.read_u8()?;
    let shard_index = reader.read_u16()?;
    let payload_len = usize::from(reader.read_u16()?);
    if payload_len == 0 || payload_len > MAX_VIDEO_SHARD_BYTES {
        return Err(DecodeError::InvalidField("video_shard.payload"));
    }
    let payload = reader.read_bytes(payload_len)?;
    let packet = VideoShardPacket {
        sequence,
        stream_id,
        frame_id,
        config_revision,
        target_display_time,
        flags,
        payload_total_len,
        shard_bytes,
        data_shards,
        parity_shards,
        group_size,
        shard_index,
        payload,
    };
    validate_video_shard_fields(&packet, version).map_err(DecodeError::InvalidField)?;
    Ok(packet)
}

fn read_telemetry_quantiles(reader: &mut Reader<'_>) -> Result<TelemetryQuantiles, DecodeError> {
    let q = TelemetryQuantiles {
        total_observations: reader.read_u64()?,
        retained_observations: reader.read_u16()?,
        minimum_ns: reader.read_u64()? as i64,
        p50_ns: reader.read_u64()? as i64,
        p95_ns: reader.read_u64()? as i64,
        maximum_ns: reader.read_u64()? as i64,
    };
    validate_telemetry_quantiles(q)
        .map_err(|_| DecodeError::InvalidField("client_telemetry.quantiles"))?;
    Ok(q)
}

fn read_sequence(reader: &mut Reader<'_>) -> Result<Sequence, DecodeError> {
    Ok(Sequence::new(reader.read_u32()?))
}

fn read_stream_id(reader: &mut Reader<'_>) -> Result<StreamId, DecodeError> {
    StreamId::new(reader.read_u32()?).ok_or(DecodeError::InvalidField("stream_id"))
}

fn read_capabilities(
    reader: &mut Reader<'_>,
    version: ProtocolVersion,
) -> Result<EndpointCapabilities, DecodeError> {
    let limits = Capabilities::new(
        reader.read_u32()?,
        reader.read_u32()?,
        reader.read_u32()?,
        reader.read_u64()?,
    )
    .map_err(|_| DecodeError::InvalidField("capabilities.limits"))?;
    let codecs = CodecSet::from_bits(reader.read_u64()?);
    let features = CapabilityFlags::from_bits(reader.read_u64()?);
    if codecs == CodecSet::EMPTY
        && (version.minor < TRACKING_GENERATION_MINOR || features == CapabilityFlags::NONE)
    {
        return Err(DecodeError::InvalidField("capabilities.codecs"));
    }
    Ok(EndpointCapabilities {
        limits,
        codecs,
        features,
    })
}

fn read_timestamp(reader: &mut Reader<'_>) -> Result<TimestampNs, DecodeError> {
    let domain = match reader.read_u8()? {
        0 => ClockDomain::Pc,
        1 => ClockDomain::Headset,
        _ => return Err(DecodeError::InvalidField("timestamp.domain")),
    };
    Ok(TimestampNs::new(domain, reader.read_u64()?))
}

fn ensure_domain(
    value: TimestampNs,
    expected: ClockDomain,
    field: &'static str,
) -> Result<(), DecodeError> {
    if value.domain() != expected {
        return Err(DecodeError::InvalidField(field));
    }
    Ok(())
}

fn read_pose(reader: &mut Reader<'_>) -> Result<Pose, DecodeError> {
    let pose = Pose {
        position: read_f32_array(reader)?,
        orientation: read_f32_array(reader)?,
        linear_velocity: read_f32_array(reader)?,
        angular_velocity: read_f32_array(reader)?,
    };
    if !pose.is_finite() {
        return Err(DecodeError::InvalidField("pose"));
    }
    Ok(pose)
}

fn read_f32_array<const N: usize>(reader: &mut Reader<'_>) -> Result<[f32; N], DecodeError> {
    let mut values = [0.0; N];
    for value in &mut values {
        *value = reader.read_f32()?;
    }
    Ok(values)
}

fn read_tracked_pose(
    reader: &mut Reader<'_>,
    version: ProtocolVersion,
) -> Result<TrackedPose, DecodeError> {
    let pose = read_pose(reader)?;
    let flags =
        PoseFlags::from_bits(reader.read_u16()?).ok_or(DecodeError::InvalidField("pose.flags"))?;
    if !pose_flags_valid_for_version(flags, version) {
        return Err(DecodeError::InvalidField("pose.flags"));
    }
    if flags.contains(PoseFlags::ORIENTATION_VALID)
        && !pose.has_normalized_orientation(ORIENTATION_TOLERANCE)
    {
        return Err(DecodeError::InvalidField("pose.orientation"));
    }
    Ok(TrackedPose { pose, flags })
}

fn read_controller(
    reader: &mut Reader<'_>,
    version: ProtocolVersion,
) -> Result<ControllerState, DecodeError> {
    let value = ControllerState {
        controller_id: ControllerId::new(reader.read_u16()?),
        tracked_pose: read_tracked_pose(reader, version)?,
        buttons: reader.read_u32()?,
        trigger: reader.read_f32()?,
        grip: reader.read_f32()?,
        thumbstick: [reader.read_f32()?, reader.read_f32()?],
    };
    if !in_unit_range(value.trigger) || !in_unit_range(value.grip) {
        return Err(DecodeError::InvalidField("tracking.controller.analog"));
    }
    if !value.thumbstick.iter().copied().all(in_signed_unit_range) {
        return Err(DecodeError::InvalidField("tracking.controller.thumbstick"));
    }
    Ok(value)
}

fn read_tracking(
    reader: &mut Reader<'_>,
    version: ProtocolVersion,
) -> Result<TrackingPacket, DecodeError> {
    let sequence = read_sequence(reader)?;
    let observed_time = read_timestamp(reader)?;
    let pose_time = read_timestamp(reader)?;
    let target_display_time = read_timestamp(reader)?;
    for (timestamp, field) in [
        (observed_time, "tracking.observed_time"),
        (pose_time, "tracking.pose_time"),
        (target_display_time, "tracking.target_display_time"),
    ] {
        ensure_domain(timestamp, ClockDomain::Headset, field)?;
    }
    if target_display_time < pose_time {
        return Err(DecodeError::InvalidField("tracking.target_display_time"));
    }
    let head = read_tracked_pose(reader, version)?;
    let presence = reader.read_u8()?;
    if presence & !0b11 != 0 {
        return Err(DecodeError::InvalidField("tracking.controller_presence"));
    }
    let mut controllers = [None, None];
    for (index, slot) in controllers.iter_mut().enumerate() {
        if presence & (1 << index) != 0 {
            *slot = Some(read_controller(reader, version)?);
        }
    }
    if controllers[0]
        .zip(controllers[1])
        .is_some_and(|(left, right)| left.controller_id == right.controller_id)
    {
        return Err(DecodeError::InvalidField("tracking.controllers"));
    }

    let reference_space_generation = if version.minor >= TRACKING_GENERATION_MINOR {
        let generation = reader.read_u32()?;
        if generation == 0 {
            return Err(DecodeError::InvalidField(
                "tracking.reference_space_generation",
            ));
        }
        Some(generation)
    } else {
        None
    };

    Ok(TrackingPacket {
        sequence,
        observed_time,
        pose_time,
        target_display_time,
        reference_space_generation,
        head,
        controllers,
    })
}

fn read_stream_configuration(
    reader: &mut Reader<'_>,
) -> Result<StreamProtocolConfiguration, DecodeError> {
    let codec = CodecId::new(reader.read_u8()?)
        .ok_or(DecodeError::InvalidField("stream_configuration.codec"))?;
    let view_layout = match reader.read_u8()? {
        0 => ViewLayout::Mono,
        1 => ViewLayout::StereoSideBySide,
        2 => ViewLayout::StereoTopBottom,
        _ => {
            return Err(DecodeError::InvalidField(
                "stream_configuration.view_layout",
            ))
        }
    };
    let stream = StreamConfiguration::new(
        reader.read_u32()?,
        reader.read_u32()?,
        reader.read_u32()?,
        reader.read_u64()?,
    )
    .map_err(|_| DecodeError::InvalidField("stream_configuration.limits"))?;
    let value = StreamProtocolConfiguration {
        stream,
        codec,
        view_layout,
    };
    validate_decoded_stream_configuration(value)?;
    Ok(value)
}

fn validate_decoded_stream_configuration(
    value: StreamProtocolConfiguration,
) -> Result<(), DecodeError> {
    match value.view_layout {
        ViewLayout::StereoSideBySide if !value.stream.width_pixels().is_multiple_of(2) => {
            Err(DecodeError::InvalidField("stream_configuration.width"))
        }
        ViewLayout::StereoTopBottom if !value.stream.height_pixels().is_multiple_of(2) => {
            Err(DecodeError::InvalidField("stream_configuration.height"))
        }
        _ => Ok(()),
    }
}

fn read_frame_metadata(reader: &mut Reader<'_>) -> Result<FrameMetadata, DecodeError> {
    let frame_id = FrameId::new(reader.read_u64()?);
    let config_revision = reader.read_u32()?;
    if config_revision == 0 {
        return Err(DecodeError::InvalidField("video.config_revision"));
    }
    let source_time = read_timestamp(reader)?;
    let target_display_time = read_timestamp(reader)?;
    let render_pose_time = read_timestamp(reader)?;
    ensure_domain(source_time, ClockDomain::Pc, "video.source_time")?;
    ensure_domain(
        target_display_time,
        ClockDomain::Headset,
        "video.target_display_time",
    )?;
    ensure_domain(
        render_pose_time,
        ClockDomain::Headset,
        "video.render_pose_time",
    )?;
    if target_display_time < render_pose_time {
        return Err(DecodeError::InvalidField("video.target_display_time"));
    }
    let render_pose = read_pose(reader)?;
    if !render_pose.has_normalized_orientation(ORIENTATION_TOLERANCE) {
        return Err(DecodeError::InvalidField("video.render_pose"));
    }
    let reference_space_generation = reader.read_u32()?;
    let flags = FrameFlags::from_bits(reader.read_u16()?)
        .ok_or(DecodeError::InvalidField("video.flags"))?;
    Ok(FrameMetadata {
        frame_id,
        config_revision,
        source_time,
        target_display_time,
        render_pose_time,
        render_pose,
        reference_space_generation,
        flags,
    })
}

fn read_video<'a>(reader: &mut Reader<'a>) -> Result<VideoPacket<'a>, DecodeError> {
    let sequence = read_sequence(reader)?;
    let stream_id = read_stream_id(reader)?;
    let metadata = read_frame_metadata(reader)?;
    let packet_index = reader.read_u16()?;
    let packet_count = reader.read_u16()?;
    if packet_count == 0
        || packet_count > MAX_VIDEO_PACKETS_PER_FRAME
        || packet_index >= packet_count
    {
        return Err(DecodeError::InvalidField("video.packet_index_or_count"));
    }
    let fragment_offset = reader.read_u32()?;
    let encoded_frame_len = reader.read_u32()?;
    if encoded_frame_len == 0 || encoded_frame_len > MAX_ENCODED_FRAME_BYTES {
        return Err(DecodeError::InvalidField("video.encoded_frame_len"));
    }
    let payload_len = usize::from(reader.read_u16()?);
    if payload_len == 0 || payload_len > MAX_VIDEO_DATA_BYTES {
        return Err(DecodeError::InvalidField("video.payload"));
    }
    let payload_len_u32 =
        u32::try_from(payload_len).map_err(|_| DecodeError::InvalidField("video.payload"))?;
    let fragment_end = fragment_offset
        .checked_add(payload_len_u32)
        .ok_or(DecodeError::InvalidField("video.fragment_offset"))?;
    if fragment_end > encoded_frame_len {
        return Err(DecodeError::InvalidField("video.fragment_offset"));
    }
    let payload = reader.read_bytes(payload_len)?;
    Ok(VideoPacket {
        sequence,
        stream_id,
        metadata,
        packet_index,
        packet_count,
        fragment_offset,
        encoded_frame_len,
        payload,
    })
}

fn read_disconnect_reason(reader: &mut Reader<'_>) -> Result<DisconnectReason, DecodeError> {
    match reader.read_u8()? {
        0 => Ok(DisconnectReason::Requested),
        1 => Ok(DisconnectReason::ProtocolError),
        2 => Ok(DisconnectReason::Timeout),
        3 => Ok(DisconnectReason::InternalError),
        _ => Err(DecodeError::InvalidField("disconnect.reason")),
    }
}

fn read_keyframe_reason(reader: &mut Reader<'_>) -> Result<KeyframeReason, DecodeError> {
    match reader.read_u8()? {
        0 => Ok(KeyframeReason::DecoderDesync),
        1 => Ok(KeyframeReason::FrameLoss),
        2 => Ok(KeyframeReason::CodecReset),
        3 => Ok(KeyframeReason::StreamRecovery),
        _ => Err(DecodeError::InvalidField("keyframe_request.reason")),
    }
}

fn read_stream_stop_reason(reader: &mut Reader<'_>) -> Result<StreamStopReason, DecodeError> {
    match reader.read_u8()? {
        0 => Ok(StreamStopReason::Requested),
        1 => Ok(StreamStopReason::RuntimeStopped),
        2 => Ok(StreamStopReason::NetworkFailure),
        3 => Ok(StreamStopReason::CodecFailure),
        4 => Ok(StreamStopReason::Reconfigure),
        _ => Err(DecodeError::InvalidField("stream_stop.reason")),
    }
}

pub(crate) struct Writer<'a> {
    output: &'a mut [u8],
    position: usize,
}

impl<'a> Writer<'a> {
    pub(crate) fn new(output: &'a mut [u8]) -> Self {
        Self {
            output,
            position: 0,
        }
    }

    fn position(&self) -> usize {
        self.position
    }

    pub(crate) fn write_bytes(&mut self, bytes: &[u8]) {
        let end = self.position + bytes.len();
        self.output[self.position..end].copy_from_slice(bytes);
        self.position = end;
    }

    pub(crate) fn write_u8(&mut self, value: u8) {
        self.write_bytes(&[value]);
    }

    pub(crate) fn write_u16(&mut self, value: u16) {
        self.write_bytes(&value.to_le_bytes());
    }

    pub(crate) fn write_u32(&mut self, value: u32) {
        self.write_bytes(&value.to_le_bytes());
    }

    pub(crate) fn write_u64(&mut self, value: u64) {
        self.write_bytes(&value.to_le_bytes());
    }

    pub(crate) fn write_u128(&mut self, value: u128) {
        self.write_bytes(&value.to_le_bytes());
    }

    pub(crate) fn write_f32(&mut self, value: f32) {
        self.write_u32(value.to_bits());
    }
}

pub(crate) struct Reader<'a> {
    input: &'a [u8],
    position: usize,
}

impl<'a> Reader<'a> {
    pub(crate) fn new(input: &'a [u8]) -> Self {
        Self { input, position: 0 }
    }

    /// Bytes not read yet.
    pub(crate) fn rest(&self) -> &'a [u8] {
        &self.input[self.position..]
    }

    fn remaining(&self) -> usize {
        self.input.len() - self.position
    }

    pub(crate) fn read_bytes(&mut self, count: usize) -> Result<&'a [u8], DecodeError> {
        let end = self
            .position
            .checked_add(count)
            .ok_or(DecodeError::InvalidField("field_length"))?;
        if end > self.input.len() {
            return Err(DecodeError::Truncated {
                needed: end,
                available: self.input.len(),
            });
        }
        let bytes = &self.input[self.position..end];
        self.position = end;
        Ok(bytes)
    }

    pub(crate) fn read_array<const N: usize>(&mut self) -> Result<[u8; N], DecodeError> {
        self.read_bytes(N)?
            .try_into()
            .map_err(|_| DecodeError::InvalidField("fixed_width_field"))
    }

    pub(crate) fn read_u8(&mut self) -> Result<u8, DecodeError> {
        Ok(self.read_array::<1>()?[0])
    }

    pub(crate) fn read_u16(&mut self) -> Result<u16, DecodeError> {
        Ok(u16::from_le_bytes(self.read_array()?))
    }

    pub(crate) fn read_u32(&mut self) -> Result<u32, DecodeError> {
        Ok(u32::from_le_bytes(self.read_array()?))
    }

    pub(crate) fn read_u64(&mut self) -> Result<u64, DecodeError> {
        Ok(u64::from_le_bytes(self.read_array()?))
    }

    pub(crate) fn read_u128(&mut self) -> Result<u128, DecodeError> {
        Ok(u128::from_le_bytes(self.read_array()?))
    }

    pub(crate) fn read_f32(&mut self) -> Result<f32, DecodeError> {
        Ok(f32::from_bits(self.read_u32()?))
    }
}
