//! Validation, encoding and decoding of the v0.12 messages (clip replay
//! buffer and OBS mirror, `STREAMERS_V1`, RFC-0010).

use crate::codec::{DecodeError, EncodeError, Reader, Writer};
use crate::messages::{ClipCommand, Message, StreamersStatus};
use crate::streamers::{ClipAction, ClipResult, StreamersFlags, KNOWN_CLIP_CODEC_BITS};
use crate::types::Sequence;
use crate::wire::{MessageType, CLIP_COMMAND_LEN, STREAMERS_STATUS_LEN};

fn status_valid(status: &StreamersStatus) -> Result<(), EncodeError> {
    if status.flags.bits() & !StreamersFlags::KNOWN_BITS != 0 {
        return Err(EncodeError::InvalidField("streamers_status.flags"));
    }
    if status.codecs & !KNOWN_CLIP_CODEC_BITS != 0 {
        return Err(EncodeError::InvalidField("streamers_status.codecs"));
    }
    Ok(())
}

/// Validates a v0.12 message and returns its payload length.
pub(crate) fn payload_len(message: &Message<'_>) -> Result<usize, EncodeError> {
    match message {
        Message::ClipCommand(_) => Ok(CLIP_COMMAND_LEN),
        Message::StreamersStatus(status) => {
            status_valid(status)?;
            Ok(STREAMERS_STATUS_LEN)
        }
        _ => Err(EncodeError::InvalidField("message")),
    }
}

/// Writes the payload of a v0.12 message already checked by [`payload_len`].
pub(crate) fn write(writer: &mut Writer<'_>, message: &Message<'_>) {
    match message {
        Message::ClipCommand(command) => {
            writer.write_u32(command.sequence.get());
            writer.write_u8(command.action as u8);
            writer.write_u8(0);
            writer.write_u8(0);
            writer.write_u8(0);
        }
        Message::StreamersStatus(status) => {
            writer.write_u32(status.sequence.get());
            writer.write_u8(status.result as u8);
            writer.write_u8(status.flags.bits());
            writer.write_u8(status.codecs);
            writer.write_u8(0);
            writer.write_u32(status.buffered_ms);
            writer.write_u32(status.ram_kib);
            writer.write_u32(status.last_clip_ms);
            writer.write_u16(status.mirror_fps_x10);
            writer.write_u16(status.saved_clips);
        }
        _ => debug_assert!(false, "not a v0.12 message"),
    }
}

/// Reads and validates the payload of a v0.12 message.
pub(crate) fn read<'a>(
    reader: &mut Reader<'a>,
    message_type: MessageType,
) -> Result<Message<'a>, DecodeError> {
    match message_type {
        MessageType::ClipCommand => Ok(Message::ClipCommand(read_clip_command(reader)?)),
        MessageType::StreamersStatus => {
            Ok(Message::StreamersStatus(read_streamers_status(reader)?))
        }
        _ => Err(DecodeError::UnknownMessageType(message_type as u8)),
    }
}

fn read_reserved_zero(reader: &mut Reader<'_>, field: &'static str) -> Result<(), DecodeError> {
    if reader.read_u8()? != 0 {
        return Err(DecodeError::InvalidField(field));
    }
    Ok(())
}

fn read_clip_command(reader: &mut Reader<'_>) -> Result<ClipCommand, DecodeError> {
    let sequence = Sequence::new(reader.read_u32()?);
    let action = ClipAction::from_wire(reader.read_u8()?)
        .ok_or(DecodeError::InvalidField("clip_command.action"))?;
    for _ in 0..3 {
        read_reserved_zero(reader, "clip_command.reserved")?;
    }
    Ok(ClipCommand { sequence, action })
}

fn read_streamers_status(reader: &mut Reader<'_>) -> Result<StreamersStatus, DecodeError> {
    let sequence = Sequence::new(reader.read_u32()?);
    let result = ClipResult::from_wire(reader.read_u8()?)
        .ok_or(DecodeError::InvalidField("streamers_status.result"))?;
    let flags = reader.read_u8()?;
    if flags & !StreamersFlags::KNOWN_BITS != 0 {
        return Err(DecodeError::InvalidField("streamers_status.flags"));
    }
    let codecs = reader.read_u8()?;
    if codecs & !KNOWN_CLIP_CODEC_BITS != 0 {
        return Err(DecodeError::InvalidField("streamers_status.codecs"));
    }
    read_reserved_zero(reader, "streamers_status.reserved")?;
    Ok(StreamersStatus {
        sequence,
        result,
        flags: StreamersFlags::from_bits(flags),
        codecs,
        buffered_ms: reader.read_u32()?,
        ram_kib: reader.read_u32()?,
        last_clip_ms: reader.read_u32()?,
        mirror_fps_x10: reader.read_u16()?,
        saved_clips: reader.read_u16()?,
    })
}
