//! v0.11 wire contract: fixed byte vectors, version and capability gating of
//! `KeyEvent` (`KEYBOARD_V1`, RFC-0009).

use snail_core::SessionId;
use snail_protocol::{
    decode_message, encode_message, message_permitted, CapabilityFlags, DecodeError, EncodeError,
    Envelope, KeyEvent, Message, MessageType, ProtocolVersion, Sequence, HEADER_LEN,
    KEYBOARD_MINOR, KEY_EVENT_LEN, MAX_KEY_CODE, PROTOCOL_MAJOR, PROTOCOL_MINOR,
};

const SESSION: SessionId = SessionId::new(0x0011_2233_4455_6677_8899_aabb_ccdd_eeff);
const SESSION_BYTES: [u8; 16] = [
    0xff, 0xee, 0xdd, 0xcc, 0xbb, 0xaa, 0x99, 0x88, 0x77, 0x66, 0x55, 0x44, 0x33, 0x22, 0x11, 0x00,
];

const fn v(minor: u16) -> ProtocolVersion {
    ProtocolVersion::new(PROTOCOL_MAJOR, minor)
}

const V11: ProtocolVersion = v(11);

fn encode(version: ProtocolVersion, message: Message<'_>) -> Result<Vec<u8>, EncodeError> {
    let mut bytes = vec![0_u8; 128];
    let len = encode_message(
        &Envelope {
            version,
            session_id: SESSION,
            message,
        },
        &mut bytes,
    )?;
    bytes.truncate(len);
    Ok(bytes)
}

fn header(len: usize) -> Vec<u8> {
    let mut bytes = b"SNXR".to_vec();
    bytes.extend_from_slice(&PROTOCOL_MAJOR.to_le_bytes());
    bytes.extend_from_slice(&11_u16.to_le_bytes());
    bytes.push(34);
    bytes.push(0);
    bytes.extend_from_slice(&[0, 0]);
    bytes.extend_from_slice(&u32::try_from(len).unwrap().to_le_bytes());
    bytes.extend_from_slice(&SESSION_BYTES);
    assert_eq!(bytes.len(), HEADER_LEN);
    bytes
}

#[test]
fn v011_constants_are_stable() {
    const { assert!(PROTOCOL_MINOR >= KEYBOARD_MINOR) };
    assert_eq!(KEYBOARD_MINOR, 11);
    assert_eq!(MessageType::KeyEvent as u8, 34);
    assert_eq!(CapabilityFlags::KEYBOARD_V1.bits(), 1 << 14);
    assert_eq!(KEY_EVENT_LEN, 7);
    assert_eq!(MAX_KEY_CODE, 0x2ff);
}

#[test]
fn key_event_has_fixed_bytes_and_round_trips() {
    let message = Message::KeyEvent(KeyEvent {
        sequence: Sequence::new(0x0102_0304),
        key: 30, // KEY_A
        pressed: true,
    });
    let bytes = encode(V11, message).unwrap();
    let mut expected = header(KEY_EVENT_LEN);
    expected.extend_from_slice(&[
        0x04, 0x03, 0x02, 0x01, // sequence
        0x1e, 0x00, // key = 30 (KEY_A)
        0x01, // pressed = true
    ]);
    assert_eq!(bytes, expected);

    let decoded = decode_message(&bytes).unwrap();
    assert_eq!(decoded.version, V11);
    assert_eq!(decoded.session_id, SESSION);
    assert_eq!(decoded.message, message);

    let release = Message::KeyEvent(KeyEvent {
        sequence: Sequence::new(0x0102_0305),
        key: 42, // KEY_LEFTSHIFT
        pressed: false,
    });
    let rel_bytes = encode(V11, release).unwrap();
    assert_eq!(decode_message(&rel_bytes).unwrap().message, release);
}

#[test]
fn key_event_needs_v011_and_capability() {
    let message = Message::KeyEvent(KeyEvent {
        sequence: Sequence::new(1),
        key: 30,
        pressed: true,
    });
    assert!(encode(v(10), message).is_err());
    let mut bytes = encode(V11, message).unwrap();
    bytes[6..8].copy_from_slice(&10_u16.to_le_bytes());
    assert!(decode_message(&bytes).is_err());

    let kbd = CapabilityFlags::KEYBOARD_V1;
    assert!(message_permitted(V11, kbd, &message));
    assert!(!message_permitted(V11, CapabilityFlags::DESKTOP_LAYER_V1, &message));
    assert!(!message_permitted(v(10), kbd, &message));
}

#[test]
fn invalid_key_events_are_rejected_both_ways() {
    for bad_key in [0_u16, MAX_KEY_CODE + 1, u16::MAX] {
        let message = Message::KeyEvent(KeyEvent {
            sequence: Sequence::new(1),
            key: bad_key,
            pressed: true,
        });
        assert_eq!(
            encode(V11, message),
            Err(EncodeError::InvalidField("key_event.key"))
        );
    }

    let good = encode(
        V11,
        Message::KeyEvent(KeyEvent {
            sequence: Sequence::new(1),
            key: 30,
            pressed: true,
        }),
    )
    .unwrap();

    // key == 0 on wire
    let mut zero_key = good.clone();
    zero_key[HEADER_LEN + 4..HEADER_LEN + 6].copy_from_slice(&0_u16.to_le_bytes());
    assert_eq!(
        decode_message(&zero_key),
        Err(DecodeError::InvalidField("key_event.key"))
    );

    // key > MAX_KEY_CODE on wire
    let mut big_key = good.clone();
    big_key[HEADER_LEN + 4..HEADER_LEN + 6]
        .copy_from_slice(&(MAX_KEY_CODE + 1).to_le_bytes());
    assert_eq!(
        decode_message(&big_key),
        Err(DecodeError::InvalidField("key_event.key"))
    );

    // pressed != 0|1 on wire
    let mut bad_pressed = good;
    bad_pressed[HEADER_LEN + 6] = 2;
    assert_eq!(
        decode_message(&bad_pressed),
        Err(DecodeError::InvalidField("key_event.pressed"))
    );
}
