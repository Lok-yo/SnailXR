//! Validation, encoding and decoding of the v0.8 messages (RFC-0007).

use snail_core::FrameId;

use crate::codec::{DecodeError, EncodeError, Reader, Writer};
use crate::messages::{Message, MotionFieldChunk, SswTelemetry};
use crate::ssw::{motion_field_decoded_len_checked, MotionFieldEncoding, MotionFieldFlags};
use crate::wire::{
    MessageType, MAX_MOTION_CHUNKS, MAX_MOTION_GRID, MAX_MOTION_SOURCE_INTERVAL_NS,
    MIN_MOTION_SOURCE_INTERVAL_NS, MOTION_CHUNK_BYTES, MOTION_FIELD_CHUNK_HEADER_LEN,
    SSW_TELEMETRY_LEN,
};

/// Validates a v0.8 message and returns its payload length.
pub(crate) fn payload_len(message: &Message<'_>) -> Result<usize, EncodeError> {
    match message {
        Message::MotionFieldChunk(chunk) => {
            let expected = chunk_payload_len(chunk).map_err(EncodeError::InvalidField)?;
            if chunk.payload.len() != expected {
                return Err(EncodeError::InvalidField("motion_field.payload"));
            }
            Ok(MOTION_FIELD_CHUNK_HEADER_LEN + expected)
        }
        Message::SswTelemetry(_) => Ok(SSW_TELEMETRY_LEN),
        _ => Err(EncodeError::InvalidField("message")),
    }
}

/// Writes the payload of a message already checked by [`payload_len`].
pub(crate) fn write(writer: &mut Writer<'_>, message: &Message<'_>) {
    match message {
        Message::MotionFieldChunk(chunk) => {
            writer.write_u64(chunk.frame_id.get());
            writer.write_u64(chunk.prev_frame_id.get());
            writer.write_u32(chunk.config_revision);
            writer.write_u32(chunk.source_interval_ns);
            writer.write_u8(chunk.eyes);
            writer.write_u8(chunk.grid_w);
            writer.write_u8(chunk.grid_h);
            writer.write_u8(chunk.block_px);
            writer.write_u8(chunk.quant);
            writer.write_u8(chunk.flags.bits());
            writer.write_u8(chunk.encoding as u8);
            writer.write_u8(chunk.chunk_index);
            writer.write_u8(chunk.chunk_count);
            writer.write_u8(0);
            writer.write_u16(chunk.payload_total);
            writer.write_bytes(chunk.payload);
        }
        Message::SswTelemetry(value) => {
            for counter in [
                value.synth_frames,
                value.real_frames,
                value.skip_no_field,
                value.skip_scene_cut,
                value.skip_revision,
                value.skip_ratio,
                value.skip_prev_mismatch,
                value.late_field,
                value.chunks_rejected,
                value.warp_gpu_us_p50,
                value.warp_gpu_us_p95,
            ] {
                writer.write_u32(counter);
            }
            writer.write_u32(value.field_lead_us_p50 as u32);
        }
        _ => debug_assert!(false, "not a v0.8 message"),
    }
}

/// Reads and validates the payload of a v0.8 message.
pub(crate) fn read<'a>(
    reader: &mut Reader<'a>,
    message_type: MessageType,
) -> Result<Message<'a>, DecodeError> {
    match message_type {
        MessageType::MotionFieldChunk => Ok(Message::MotionFieldChunk(read_chunk(reader)?)),
        MessageType::SswTelemetry => Ok(Message::SswTelemetry(SswTelemetry {
            synth_frames: reader.read_u32()?,
            real_frames: reader.read_u32()?,
            skip_no_field: reader.read_u32()?,
            skip_scene_cut: reader.read_u32()?,
            skip_revision: reader.read_u32()?,
            skip_ratio: reader.read_u32()?,
            skip_prev_mismatch: reader.read_u32()?,
            late_field: reader.read_u32()?,
            chunks_rejected: reader.read_u32()?,
            warp_gpu_us_p50: reader.read_u32()?,
            warp_gpu_us_p95: reader.read_u32()?,
            field_lead_us_p50: reader.read_u32()? as i32,
        })),
        _ => Err(DecodeError::UnknownMessageType(message_type as u8)),
    }
}

fn read_chunk<'a>(reader: &mut Reader<'a>) -> Result<MotionFieldChunk<'a>, DecodeError> {
    let frame_id = FrameId::new(reader.read_u64()?);
    let prev_frame_id = FrameId::new(reader.read_u64()?);
    let config_revision = reader.read_u32()?;
    let source_interval_ns = reader.read_u32()?;
    let eyes = reader.read_u8()?;
    let grid_w = reader.read_u8()?;
    let grid_h = reader.read_u8()?;
    let block_px = reader.read_u8()?;
    let quant = reader.read_u8()?;
    let flags = MotionFieldFlags::from_bits(reader.read_u8()?)
        .ok_or(DecodeError::InvalidField("motion_field.flags"))?;
    let encoding = MotionFieldEncoding::from_wire(reader.read_u8()?)
        .ok_or(DecodeError::InvalidField("motion_field.encoding"))?;
    let chunk_index = reader.read_u8()?;
    let chunk_count = reader.read_u8()?;
    if reader.read_u8()? != 0 {
        return Err(DecodeError::InvalidField("motion_field.reserved"));
    }
    let payload_total = reader.read_u16()?;
    let mut chunk = MotionFieldChunk {
        frame_id,
        prev_frame_id,
        config_revision,
        source_interval_ns,
        eyes,
        grid_w,
        grid_h,
        block_px,
        quant,
        flags,
        encoding,
        chunk_index,
        chunk_count,
        payload_total,
        payload: &[],
    };
    let expected = chunk_payload_len(&chunk).map_err(DecodeError::InvalidField)?;
    chunk.payload = reader.read_bytes(expected)?;
    Ok(chunk)
}

/// Checks every header field of `chunk` (not its payload) and returns the
/// exact number of payload bytes the chunk must carry.
fn chunk_payload_len(chunk: &MotionFieldChunk<'_>) -> Result<usize, &'static str> {
    if chunk.prev_frame_id.get() >= chunk.frame_id.get() {
        return Err("motion_field.prev_frame_id");
    }
    if chunk.config_revision == 0 {
        return Err("motion_field.config_revision");
    }
    if !(MIN_MOTION_SOURCE_INTERVAL_NS..=MAX_MOTION_SOURCE_INTERVAL_NS)
        .contains(&chunk.source_interval_ns)
    {
        return Err("motion_field.source_interval_ns");
    }
    if chunk.eyes != 2 {
        return Err("motion_field.eyes");
    }
    if !(1..=MAX_MOTION_GRID).contains(&chunk.grid_w)
        || !(1..=MAX_MOTION_GRID).contains(&chunk.grid_h)
    {
        return Err("motion_field.grid");
    }
    if !matches!(chunk.block_px, 8 | 16 | 32) {
        return Err("motion_field.block_px");
    }
    if !matches!(chunk.quant, 1 | 2 | 4) {
        return Err("motion_field.quant");
    }
    if !chunk.flags.is_valid_v1() {
        return Err("motion_field.flags");
    }
    let decoded_len = motion_field_decoded_len_checked(chunk.eyes, chunk.grid_w, chunk.grid_h)
        .ok_or("motion_field.decoded_len")?;
    let total = usize::from(chunk.payload_total);
    if total == 0 || (chunk.encoding == MotionFieldEncoding::Raw && total != decoded_len) {
        return Err("motion_field.payload_total");
    }
    if chunk.chunk_count == 0
        || chunk.chunk_count > MAX_MOTION_CHUNKS
        || usize::from(chunk.chunk_count) != total.div_ceil(MOTION_CHUNK_BYTES)
    {
        return Err("motion_field.chunk_count");
    }
    if chunk.chunk_index >= chunk.chunk_count {
        return Err("motion_field.chunk_index");
    }
    Ok(if chunk.chunk_index + 1 < chunk.chunk_count {
        MOTION_CHUNK_BYTES
    } else {
        total - usize::from(chunk.chunk_index) * MOTION_CHUNK_BYTES
    })
}
