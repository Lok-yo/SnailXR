//! Validation, encoding and decoding of the v0.10 messages (native desktop
//! layer stream).

use snail_core::FrameId;

use crate::codec::{DecodeError, EncodeError, Reader, Writer};
use crate::messages::{DesktopLayerConfig, DesktopLayerStream, Message};
use crate::types::{CodecId, Sequence, StreamId};
use crate::wire::{MessageType, DESKTOP_LAYER_STREAM_LEN};

/// Smallest encoded side of a layer stream in pixels.
pub const MIN_DESKTOP_LAYER_SIDE: u16 = 64;
/// Largest encoded side of a layer stream in pixels.
pub const MAX_DESKTOP_LAYER_SIDE: u16 = 4_096;

fn side_valid(side: u16) -> bool {
    side.is_multiple_of(2) && (MIN_DESKTOP_LAYER_SIDE..=MAX_DESKTOP_LAYER_SIDE).contains(&side)
}

fn layer_valid(config: &DesktopLayerConfig) -> Result<(), &'static str> {
    if config.config_revision == 0 {
        return Err("desktop_layer_stream.config_revision");
    }
    if config.codec != CodecId::AVC && config.codec != CodecId::HEVC {
        return Err("desktop_layer_stream.codec");
    }
    if !side_valid(config.width) || !side_valid(config.height) {
        return Err("desktop_layer_stream.size");
    }
    if config.source_id == 0 {
        return Err("desktop_layer_stream.source_id");
    }
    Ok(())
}

/// Validates a v0.10 message and returns its payload length.
pub(crate) fn payload_len(message: &Message<'_>) -> Result<usize, EncodeError> {
    match message {
        Message::DesktopLayerStream(value) => {
            if let Some(config) = &value.stream {
                layer_valid(config).map_err(EncodeError::InvalidField)?;
            }
            Ok(DESKTOP_LAYER_STREAM_LEN)
        }
        _ => Err(EncodeError::InvalidField("message")),
    }
}

/// Writes the payload of a v0.10 message already checked by [`payload_len`].
pub(crate) fn write(writer: &mut Writer<'_>, message: &Message<'_>) {
    match message {
        Message::DesktopLayerStream(value) => {
            writer.write_u32(value.sequence.get());
            match value.stream {
                Some(config) => {
                    writer.write_u32(config.stream_id.get());
                    writer.write_u32(config.config_revision);
                    writer.write_u64(config.initial_frame_id.get());
                    writer.write_u8(config.codec.get());
                    writer.write_u8(0);
                    writer.write_u16(config.width);
                    writer.write_u16(config.height);
                    writer.write_u32(config.source_id);
                }
                None => writer.write_bytes(&[0; DESKTOP_LAYER_STREAM_LEN - 4]),
            }
        }
        _ => debug_assert!(false, "not a v0.10 message"),
    }
}

/// Reads and validates the payload of a v0.10 message.
pub(crate) fn read<'a>(
    reader: &mut Reader<'a>,
    message_type: MessageType,
) -> Result<Message<'a>, DecodeError> {
    match message_type {
        MessageType::DesktopLayerStream => Ok(Message::DesktopLayerStream(
            read_desktop_layer_stream(reader)?,
        )),
        _ => Err(DecodeError::UnknownMessageType(message_type as u8)),
    }
}

fn read_desktop_layer_stream(reader: &mut Reader<'_>) -> Result<DesktopLayerStream, DecodeError> {
    let sequence = Sequence::new(reader.read_u32()?);
    let stream_id = reader.read_u32()?;
    let config_revision = reader.read_u32()?;
    let initial_frame_id = reader.read_u64()?;
    let codec = reader.read_u8()?;
    let reserved = reader.read_u8()?;
    let width = reader.read_u16()?;
    let height = reader.read_u16()?;
    let source_id = reader.read_u32()?;
    if reserved != 0 {
        return Err(DecodeError::InvalidField("desktop_layer_stream.reserved"));
    }
    let Some(stream_id) = StreamId::new(stream_id) else {
        let stopped = config_revision == 0
            && initial_frame_id == 0
            && codec == 0
            && width == 0
            && height == 0
            && source_id == 0;
        return if stopped {
            Ok(DesktopLayerStream {
                sequence,
                stream: None,
            })
        } else {
            Err(DecodeError::InvalidField("desktop_layer_stream.stopped"))
        };
    };
    let codec =
        CodecId::new(codec).ok_or(DecodeError::InvalidField("desktop_layer_stream.codec"))?;
    let config = DesktopLayerConfig {
        stream_id,
        config_revision,
        initial_frame_id: FrameId::new(initial_frame_id),
        codec,
        width,
        height,
        source_id,
    };
    layer_valid(&config).map_err(DecodeError::InvalidField)?;
    Ok(DesktopLayerStream {
        sequence,
        stream: Some(config),
    })
}
