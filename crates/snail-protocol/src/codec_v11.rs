//! Validation, encoding and decoding of the v0.11 messages (virtual keyboard,
//! RFC-0009).

use crate::codec::{DecodeError, EncodeError, Reader, Writer};
use crate::messages::{KeyEvent, Message};
use crate::types::Sequence;
use crate::wire::{MessageType, KEY_EVENT_LEN, MAX_KEY_CODE};

const fn key_code_valid(key: u16) -> bool {
    key != 0 && key <= MAX_KEY_CODE
}

/// Validates a v0.11 message and returns its payload length.
pub(crate) fn payload_len(message: &Message<'_>) -> Result<usize, EncodeError> {
    match message {
        Message::KeyEvent(event) => {
            if !key_code_valid(event.key) {
                return Err(EncodeError::InvalidField("key_event.key"));
            }
            Ok(KEY_EVENT_LEN)
        }
        _ => Err(EncodeError::InvalidField("message")),
    }
}

/// Writes the payload of a v0.11 message already checked by [`payload_len`].
pub(crate) fn write(writer: &mut Writer<'_>, message: &Message<'_>) {
    match message {
        Message::KeyEvent(event) => {
            writer.write_u32(event.sequence.get());
            writer.write_u16(event.key);
            writer.write_u8(u8::from(event.pressed));
        }
        _ => debug_assert!(false, "not a v0.11 message"),
    }
}

/// Reads and validates the payload of a v0.11 message.
pub(crate) fn read<'a>(
    reader: &mut Reader<'a>,
    message_type: MessageType,
) -> Result<Message<'a>, DecodeError> {
    match message_type {
        MessageType::KeyEvent => Ok(Message::KeyEvent(read_key_event(reader)?)),
        _ => Err(DecodeError::UnknownMessageType(message_type as u8)),
    }
}

fn read_key_event(reader: &mut Reader<'_>) -> Result<KeyEvent, DecodeError> {
    let sequence = Sequence::new(reader.read_u32()?);
    let key = reader.read_u16()?;
    if !key_code_valid(key) {
        return Err(DecodeError::InvalidField("key_event.key"));
    }
    let pressed = match reader.read_u8()? {
        0 => false,
        1 => true,
        _ => return Err(DecodeError::InvalidField("key_event.pressed")),
    };
    Ok(KeyEvent {
        sequence,
        key,
        pressed,
    })
}
