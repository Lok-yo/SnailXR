//! v0.12 wire contract: fixed byte vectors, version and capability gating of
//! `ClipCommand` and `StreamersStatus` (`STREAMERS_V1`, RFC-0010).

use snail_core::SessionId;
use snail_protocol::{
    capability_negotiated, decode_message, decode_message_prefix, encode_message,
    message_permitted, CapabilityFlags, ClipAction, ClipCodec, ClipCommand, ClipQuality,
    ClipResult, DecodeError, EncodeError, Envelope, Message, MessageType, ProtocolVersion,
    Sequence, SettingApply, SettingDescriptor, SettingId, SettingRange, SettingValue,
    SettingsSnapshot, SpectatorView, StreamersFlags, StreamersStatus, WireList, CLIP_CODEC_RANGE,
    CLIP_COMMAND_LEN, CLIP_QUALITY_RANGE, CLIP_SECONDS_DEFAULT_INDEX, CLIP_SECONDS_RANGE,
    HEADER_LEN, PROTOCOL_MAJOR, PROTOCOL_MINOR, SPECTATOR_RESOLUTION_DEFAULT_INDEX,
    SPECTATOR_RESOLUTION_RANGE, SPECTATOR_VIEW_RANGE, STREAMERS_MINOR, STREAMERS_STATUS_LEN,
};

const SESSION: SessionId = SessionId::new(0x0011_2233_4455_6677_8899_aabb_ccdd_eeff);
const SESSION_BYTES: [u8; 16] = [
    0xff, 0xee, 0xdd, 0xcc, 0xbb, 0xaa, 0x99, 0x88, 0x77, 0x66, 0x55, 0x44, 0x33, 0x22, 0x11, 0x00,
];

const fn v(minor: u16) -> ProtocolVersion {
    ProtocolVersion::new(PROTOCOL_MAJOR, minor)
}

const V12: ProtocolVersion = v(12);

fn encode(version: ProtocolVersion, message: Message<'_>) -> Result<Vec<u8>, EncodeError> {
    let mut bytes = vec![0_u8; 512];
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

fn header(tag: u8, len: usize) -> Vec<u8> {
    let mut bytes = b"SNXR".to_vec();
    bytes.extend_from_slice(&PROTOCOL_MAJOR.to_le_bytes());
    bytes.extend_from_slice(&12_u16.to_le_bytes());
    bytes.push(tag);
    bytes.push(0);
    bytes.extend_from_slice(&[0, 0]);
    bytes.extend_from_slice(&u32::try_from(len).unwrap().to_le_bytes());
    bytes.extend_from_slice(&SESSION_BYTES);
    assert_eq!(bytes.len(), HEADER_LEN);
    bytes
}

fn status() -> StreamersStatus {
    StreamersStatus {
        sequence: Sequence::new(0x0102_0304),
        result: ClipResult::Saved,
        flags: StreamersFlags::RECORDING.union(StreamersFlags::OBS_CONNECTED),
        codecs: ClipCodec::H264.bit() | ClipCodec::Hevc.bit() | ClipCodec::Av1.bit(),
        buffered_ms: 30_500,
        ram_kib: 81_920,
        last_clip_ms: 30_000,
        mirror_fps_x10: 600,
        saved_clips: 3,
    }
}

#[test]
fn v012_constants_are_stable() {
    const { assert!(PROTOCOL_MINOR >= STREAMERS_MINOR) };
    assert_eq!(STREAMERS_MINOR, 12);
    assert_eq!(MessageType::ClipCommand as u8, 37);
    assert_eq!(MessageType::StreamersStatus as u8, 38);
    assert_eq!(CapabilityFlags::STREAMERS_V1.bits(), 1 << 16);
    assert_eq!(CLIP_COMMAND_LEN, 8);
    assert_eq!(STREAMERS_STATUS_LEN, 24);
    let ids = [
        SettingId::CLIPS_ENABLED,
        SettingId::CLIP_SECONDS,
        SettingId::CLIP_QUALITY,
        SettingId::CLIP_MIC,
        SettingId::MIRROR_ENABLED,
        SettingId::SPECTATOR_RESOLUTION,
        SettingId::SPECTATOR_VIEW,
        SettingId::CLIP_CODEC,
    ];
    for (i, id) in ids.iter().enumerate() {
        assert_eq!(usize::from(id.get()), 29 + i);
    }
}

#[test]
fn clip_command_has_fixed_bytes_and_round_trips() {
    let message = Message::ClipCommand(ClipCommand {
        sequence: Sequence::new(0x0102_0304),
        action: ClipAction::Save,
    });
    let bytes = encode(V12, message).unwrap();
    let mut expected = header(37, CLIP_COMMAND_LEN);
    expected.extend_from_slice(&[0x04, 0x03, 0x02, 0x01, 0x01, 0, 0, 0]);
    assert_eq!(bytes, expected);
    let decoded = decode_message(&bytes).unwrap();
    assert_eq!(decoded.version, V12);
    assert_eq!(decoded.message, message);
}

#[test]
fn streamers_status_has_fixed_bytes_and_round_trips() {
    let message = Message::StreamersStatus(status());
    let bytes = encode(V12, message).unwrap();
    let mut expected = header(38, STREAMERS_STATUS_LEN);
    expected.extend_from_slice(&[
        0x04, 0x03, 0x02, 0x01, // sequence
        0x01, // result = Saved
        0x05, // flags = RECORDING | OBS_CONNECTED
        0x07, // codecs = H.264 | HEVC | AV1
        0x00, // reserved
        0x24, 0x77, 0x00, 0x00, // buffered_ms = 30,500
        0x00, 0x40, 0x01, 0x00, // ram_kib = 81,920
        0x30, 0x75, 0x00, 0x00, // last_clip_ms = 30,000
        0x58, 0x02, // mirror_fps_x10 = 600
        0x03, 0x00, // saved_clips = 3
    ]);
    assert_eq!(bytes, expected);
    assert_eq!(decode_message(&bytes).unwrap().message, message);
}

#[test]
fn streamers_messages_need_v012_and_capability() {
    let save = Message::ClipCommand(ClipCommand {
        sequence: Sequence::new(1),
        action: ClipAction::Save,
    });
    let report = Message::StreamersStatus(status());
    for message in [save, report] {
        assert!(encode(v(11), message).is_err());
        let mut bytes = encode(V12, message).unwrap();
        bytes[6..8].copy_from_slice(&11_u16.to_le_bytes());
        assert!(decode_message(&bytes).is_err());
        let streamers = CapabilityFlags::STREAMERS_V1;
        assert!(message_permitted(V12, streamers, &message));
        assert!(!message_permitted(
            V12,
            CapabilityFlags::KEYBOARD_V1,
            &message
        ));
        assert!(!message_permitted(v(11), streamers, &message));
    }
}

#[test]
fn invalid_streamers_fields_are_rejected_both_ways() {
    let mut bad = status();
    bad.flags = StreamersFlags::from_bits(1 << 7);
    assert_eq!(
        encode(V12, Message::StreamersStatus(bad)),
        Err(EncodeError::InvalidField("streamers_status.flags"))
    );
    let mut bad = status();
    bad.codecs = 1 << 3;
    assert_eq!(
        encode(V12, Message::StreamersStatus(bad)),
        Err(EncodeError::InvalidField("streamers_status.codecs"))
    );

    let good_status = encode(V12, Message::StreamersStatus(status())).unwrap();
    let cases: [(usize, u8, &str); 4] = [
        (4, 7, "streamers_status.result"),
        (5, 0x20, "streamers_status.flags"),
        (6, 0x08, "streamers_status.codecs"),
        (7, 1, "streamers_status.reserved"),
    ];
    for (offset, value, field) in cases {
        let mut bytes = good_status.clone();
        bytes[HEADER_LEN + offset] = value;
        assert_eq!(
            decode_message(&bytes),
            Err(DecodeError::InvalidField(field))
        );
    }

    let good_command = encode(
        V12,
        Message::ClipCommand(ClipCommand {
            sequence: Sequence::new(1),
            action: ClipAction::Status,
        }),
    )
    .unwrap();
    for (offset, value, field) in [
        (4_usize, 0_u8, "clip_command.action"),
        (4, 3, "clip_command.action"),
        (5, 1, "clip_command.reserved"),
        (6, 1, "clip_command.reserved"),
        (7, 1, "clip_command.reserved"),
    ] {
        let mut bytes = good_command.clone();
        bytes[HEADER_LEN + offset] = value;
        assert_eq!(
            decode_message(&bytes),
            Err(DecodeError::InvalidField(field))
        );
    }
}

#[test]
fn clip_command_status_vector_and_validation_edge_cases() {
    let status_cmd = Message::ClipCommand(ClipCommand {
        sequence: Sequence::new(0x0506_0708),
        action: ClipAction::Status,
    });
    let bytes = encode(V12, status_cmd).unwrap();
    let mut expected = header(37, CLIP_COMMAND_LEN);
    expected.extend_from_slice(&[0x08, 0x07, 0x06, 0x05, 0x02, 0, 0, 0]);
    assert_eq!(bytes, expected);
    assert_eq!(decode_message(&bytes).unwrap().message, status_cmd);

    let report = encode(V12, Message::StreamersStatus(status())).unwrap();
    for msg in [&bytes, &report] {
        for cut in HEADER_LEN..msg.len() {
            assert!(
                matches!(decode_message(&msg[..cut]), Err(DecodeError::Truncated { .. })),
                "cut {cut}"
            );
        }
        let mut trailing = msg.clone();
        trailing.push(0xaa);
        let payload_len = u32::try_from(trailing.len() - HEADER_LEN).unwrap();
        trailing[12..16].copy_from_slice(&payload_len.to_le_bytes());
        assert_eq!(decode_message(&trailing), Err(DecodeError::TrailingBytes(1)));
        // Forward-compatible optional suffix at v(14).
        trailing[6..8].copy_from_slice(&14_u16.to_le_bytes());
        assert!(decode_message_prefix(&trailing).is_ok());
    }

    // Zero session ID rejected on encode and decode.
    assert_eq!(
        encode_message(
            &Envelope {
                version: V12,
                session_id: SessionId::new(0),
                message: status_cmd,
            },
            &mut [0_u8; 128],
        ),
        Err(EncodeError::InvalidSession)
    );
    let mut zero_sid = bytes.clone();
    zero_sid[16..32].fill(0);
    assert_eq!(
        decode_message(&zero_sid),
        Err(DecodeError::InvalidField("session_id"))
    );

    // Reserved FBT tags 35 and 36 and bit 1<<15 remain unallocated in Streamers.
    for tag in [35_u8, 36] {
        let reserved = header(tag, 4);
        assert_eq!(
            decode_message(&[reserved, vec![0; 4]].concat()),
            Err(DecodeError::UnknownMessageType(tag))
        );
    }
    let fbt_bit = CapabilityFlags::from_bits(1 << 15);
    assert!(!capability_negotiated(V12, fbt_bit, fbt_bit));
}

#[test]
fn streamers_settings_29_to_36_round_trip_in_snapshot() {
    let entries = [
        SettingDescriptor {
            id: SettingId::CLIPS_ENABLED,
            value: SettingValue::Bool(true),
            range: SettingRange::Bool,
            apply: SettingApply::Live,
        },
        SettingDescriptor {
            id: SettingId::CLIP_SECONDS,
            value: SettingValue::Enum(CLIP_SECONDS_DEFAULT_INDEX),
            range: CLIP_SECONDS_RANGE,
            apply: SettingApply::Live,
        },
        SettingDescriptor {
            id: SettingId::CLIP_QUALITY,
            value: SettingValue::Enum(ClipQuality::High as u8),
            range: CLIP_QUALITY_RANGE,
            apply: SettingApply::Live,
        },
        SettingDescriptor {
            id: SettingId::CLIP_MIC,
            value: SettingValue::Bool(false),
            range: SettingRange::Bool,
            apply: SettingApply::Live,
        },
        SettingDescriptor {
            id: SettingId::MIRROR_ENABLED,
            value: SettingValue::Bool(true),
            range: SettingRange::Bool,
            apply: SettingApply::Live,
        },
        SettingDescriptor {
            id: SettingId::SPECTATOR_RESOLUTION,
            value: SettingValue::Enum(SPECTATOR_RESOLUTION_DEFAULT_INDEX),
            range: SPECTATOR_RESOLUTION_RANGE,
            apply: SettingApply::Live,
        },
        SettingDescriptor {
            id: SettingId::SPECTATOR_VIEW,
            value: SettingValue::Enum(SpectatorView::Wide as u8),
            range: SPECTATOR_VIEW_RANGE,
            apply: SettingApply::Live,
        },
        SettingDescriptor {
            id: SettingId::CLIP_CODEC,
            value: SettingValue::Enum(ClipCodec::Av1 as u8),
            range: CLIP_CODEC_RANGE,
            apply: SettingApply::Live,
        },
    ];
    let msg = Message::SettingsSnapshot(SettingsSnapshot {
        sequence: Sequence::new(42),
        revision: 9,
        settings: WireList::new(&entries),
    });
    let bytes = encode(V12, msg).unwrap();
    let decoded = decode_message(&bytes).unwrap();
    assert_eq!(decoded.message, msg);
}
