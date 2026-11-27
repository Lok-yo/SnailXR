//! Validation, encoding and decoding of the v0.9 messages (audio RFC-0008 and in-VR desktop overlay).

use crate::audio::{
    audio_payload_len_checked, AudioCodecId, AudioDirection, DEFAULT_AUDIO_SAMPLE_RATE_HZ,
};
use crate::codec::{DecodeError, EncodeError, Reader, Writer};
use crate::messages::{AudioPacket, DesktopOverlay, Message};
use crate::types::{Sequence, StreamId};
use crate::wire::{MessageType, AUDIO_PACKET_HEADER_LEN, DESKTOP_OVERLAY_LEN};

fn desktop_overlay_valid(overlay: &DesktopOverlay) -> Result<(), &'static str> {
    if !overlay.position.iter().all(|v| v.is_finite()) {
        return Err("desktop_overlay.position");
    }
    if !overlay.orientation.iter().all(|v| v.is_finite()) {
        return Err("desktop_overlay.orientation");
    }
    if !overlay.size.iter().all(|v| v.is_finite()) {
        return Err("desktop_overlay.size");
    }
    if overlay.visible {
        let [x, y, z, w] = overlay.orientation;
        let norm = (x * x + y * y + z * z + w * w).sqrt();
        if (norm - 1.0).abs() > 1e-2 {
            return Err("desktop_overlay.orientation");
        }
        if overlay.size[0] <= 0.0
            || overlay.size[1] <= 0.0
            || overlay.size[0] > 20.0
            || overlay.size[1] > 20.0
        {
            return Err("desktop_overlay.size");
        }
    }
    Ok(())
}

/// Validates a v0.9 message and returns its payload length.
pub(crate) fn payload_len(message: &Message<'_>) -> Result<usize, EncodeError> {
    match message {
        Message::AudioPacket(packet) => {
            let expected = packet_payload_len(packet).map_err(EncodeError::InvalidField)?;
            if packet.payload.len() != expected {
                return Err(EncodeError::InvalidField("audio_packet.payload"));
            }
            Ok(AUDIO_PACKET_HEADER_LEN + expected)
        }
        Message::DesktopOverlay(overlay) => {
            desktop_overlay_valid(overlay).map_err(EncodeError::InvalidField)?;
            Ok(DESKTOP_OVERLAY_LEN)
        }
        _ => Err(EncodeError::InvalidField("message")),
    }
}

/// Writes the payload of a v0.9 message already checked by [`payload_len`].
pub(crate) fn write(writer: &mut Writer<'_>, message: &Message<'_>) {
    match message {
        Message::AudioPacket(packet) => {
            writer.write_u32(packet.sequence.get());
            writer.write_u32(packet.stream_id.get());
            writer.write_u8(packet.direction as u8);
            writer.write_u8(packet.codec as u8);
            writer.write_u8(packet.channels);
            writer.write_u8(0);
            writer.write_u16(packet.sample_rate_hz);
            writer.write_u16(packet.frame_samples);
            writer.write_bytes(packet.payload);
        }
        Message::DesktopOverlay(value) => {
            writer.write_u32(value.sequence.get());
            writer.write_u32(value.source_id);
            writer.write_u8(u8::from(value.visible));
            for c in value.position {
                writer.write_f32(c);
            }
            for c in value.orientation {
                writer.write_f32(c);
            }
            for c in value.size {
                writer.write_f32(c);
            }
        }
        _ => debug_assert!(false, "not a v0.9 message"),
    }
}

/// Reads and validates the payload of a v0.9 message.
pub(crate) fn read<'a>(
    reader: &mut Reader<'a>,
    message_type: MessageType,
) -> Result<Message<'a>, DecodeError> {
    match message_type {
        MessageType::AudioPacket => Ok(Message::AudioPacket(read_audio_packet(reader)?)),
        MessageType::DesktopOverlay => Ok(Message::DesktopOverlay(read_desktop_overlay(reader)?)),
        _ => Err(DecodeError::UnknownMessageType(message_type as u8)),
    }
}

fn read_desktop_overlay(reader: &mut Reader<'_>) -> Result<DesktopOverlay, DecodeError> {
    let sequence = Sequence::new(reader.read_u32()?);
    let source_id = reader.read_u32()?;
    let visible = match reader.read_u8()? {
        0 => false,
        1 => true,
        _ => return Err(DecodeError::InvalidField("desktop_overlay.visible")),
    };
    let position = [reader.read_f32()?, reader.read_f32()?, reader.read_f32()?];
    let orientation = [
        reader.read_f32()?,
        reader.read_f32()?,
        reader.read_f32()?,
        reader.read_f32()?,
    ];
    let size = [reader.read_f32()?, reader.read_f32()?];
    let overlay = DesktopOverlay {
        sequence,
        source_id,
        visible,
        position,
        orientation,
        size,
    };
    desktop_overlay_valid(&overlay).map_err(DecodeError::InvalidField)?;
    Ok(overlay)
}

fn read_audio_packet<'a>(reader: &mut Reader<'a>) -> Result<AudioPacket<'a>, DecodeError> {
    let sequence = Sequence::new(reader.read_u32()?);
    let stream_id =
        StreamId::new(reader.read_u32()?).ok_or(DecodeError::InvalidField("stream_id"))?;
    let direction = AudioDirection::from_wire(reader.read_u8()?)
        .ok_or(DecodeError::InvalidField("audio_packet.direction"))?;
    let codec = AudioCodecId::from_wire(reader.read_u8()?)
        .ok_or(DecodeError::InvalidField("audio_packet.codec"))?;
    let channels = reader.read_u8()?;
    if reader.read_u8()? != 0 {
        return Err(DecodeError::InvalidField("audio_packet.reserved"));
    }
    let sample_rate_hz = reader.read_u16()?;
    let frame_samples = reader.read_u16()?;
    let mut packet = AudioPacket {
        sequence,
        stream_id,
        direction,
        codec,
        channels,
        sample_rate_hz,
        frame_samples,
        payload: &[],
    };
    let expected = packet_payload_len(&packet).map_err(DecodeError::InvalidField)?;
    packet.payload = reader.read_bytes(expected)?;
    Ok(packet)
}

fn packet_payload_len(packet: &AudioPacket<'_>) -> Result<usize, &'static str> {
    if packet.sample_rate_hz != DEFAULT_AUDIO_SAMPLE_RATE_HZ {
        return Err("audio_packet.sample_rate_hz");
    }
    if !matches!(
        (packet.direction, packet.channels),
        (AudioDirection::Downlink, 1 | 2) | (AudioDirection::UplinkMic, 1 | 2)
    ) {
        return Err("audio_packet.channels");
    }
    audio_payload_len_checked(packet.codec, packet.channels, packet.frame_samples)
        .ok_or("audio_packet.frame_samples")
}
