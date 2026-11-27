//! v0.10 wire contract: fixed byte vectors, version and capability gating of
//! `DesktopLayerStream` (`DESKTOP_LAYER_V1`) and the desktop settings 22–23.

use snail_core::{FrameId, SessionId};
use snail_protocol::{
    decode_message, encode_message, message_permitted, CapabilityFlags, CodecId, DecodeError,
    DesktopLayerConfig, DesktopLayerStream, EncodeError, Envelope, Message, MessageType,
    ProtocolVersion, Sequence, SettingId, SettingRange, StreamId, DESKTOP_BITRATE_DEFAULT_KBPS,
    DESKTOP_BITRATE_RANGE, DESKTOP_LAYER_MINOR, DESKTOP_LAYER_STREAM_LEN,
    DESKTOP_RESOLUTION_HEIGHTS, DESKTOP_RESOLUTION_RANGE, HEADER_LEN, PROTOCOL_MAJOR,
    PROTOCOL_MINOR,
};

const SESSION: SessionId = SessionId::new(0x0011_2233_4455_6677_8899_aabb_ccdd_eeff);
const SESSION_BYTES: [u8; 16] = [
    0xff, 0xee, 0xdd, 0xcc, 0xbb, 0xaa, 0x99, 0x88, 0x77, 0x66, 0x55, 0x44, 0x33, 0x22, 0x11, 0x00,
];

const fn v(minor: u16) -> ProtocolVersion {
    ProtocolVersion::new(PROTOCOL_MAJOR, minor)
}

const V10: ProtocolVersion = v(10);

fn running() -> DesktopLayerStream {
    DesktopLayerStream {
        sequence: Sequence::new(7),
        stream: Some(DesktopLayerConfig {
            stream_id: StreamId::new(0x0102_0304).unwrap(),
            config_revision: 5,
            initial_frame_id: FrameId::new(0x1122_3344_5566_7788),
            codec: CodecId::HEVC,
            width: 1920,
            height: 1080,
            source_id: 0x55,
        }),
    }
}

fn encode(version: ProtocolVersion, message: Message<'_>) -> Result<Vec<u8>, EncodeError> {
    let mut bytes = vec![0_u8; 256];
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
    bytes.extend_from_slice(&10_u16.to_le_bytes());
    bytes.push(33);
    bytes.push(0);
    bytes.extend_from_slice(&[0, 0]);
    bytes.extend_from_slice(&u32::try_from(len).unwrap().to_le_bytes());
    bytes.extend_from_slice(&SESSION_BYTES);
    assert_eq!(bytes.len(), HEADER_LEN);
    bytes
}

#[rustfmt::skip]
const RUNNING_PAYLOAD: [u8; DESKTOP_LAYER_STREAM_LEN] = [
    0x07, 0x00, 0x00, 0x00,                         // sequence
    0x04, 0x03, 0x02, 0x01,                         // stream_id
    0x05, 0x00, 0x00, 0x00,                         // config_revision
    0x88, 0x77, 0x66, 0x55, 0x44, 0x33, 0x22, 0x11, // initial_frame_id
    0x02,                                           // codec HEVC
    0x00,                                           // reserved
    0x80, 0x07,                                     // width 1920
    0x38, 0x04,                                     // height 1080
    0x55, 0x00, 0x00, 0x00,                         // source_id
];

#[test]
fn v010_constants_are_stable() {
    const { assert!(PROTOCOL_MINOR >= DESKTOP_LAYER_MINOR) };
    assert_eq!(DESKTOP_LAYER_MINOR, 10);
    assert_eq!(MessageType::DesktopLayerStream as u8, 33);
    assert_eq!(CapabilityFlags::DESKTOP_LAYER_V1.bits(), 1 << 13);
    assert_eq!(DESKTOP_LAYER_STREAM_LEN, 30);
    assert_eq!(SettingId::DESKTOP_RESOLUTION.get(), 22);
    assert_eq!(SettingId::DESKTOP_BITRATE_KBPS.get(), 23);
}

#[test]
fn running_layer_stream_has_fixed_bytes_and_round_trips() {
    let message = Message::DesktopLayerStream(running());
    let bytes = encode(V10, message).unwrap();
    let mut expected = header(DESKTOP_LAYER_STREAM_LEN);
    expected.extend_from_slice(&RUNNING_PAYLOAD);
    assert_eq!(bytes, expected);
    let decoded = decode_message(&bytes).unwrap();
    assert_eq!(decoded.version, V10);
    assert_eq!(decoded.message, message);
}

#[test]
fn stopped_layer_stream_is_all_zero_after_the_sequence() {
    let message = Message::DesktopLayerStream(DesktopLayerStream {
        sequence: Sequence::new(9),
        stream: None,
    });
    let bytes = encode(V10, message).unwrap();
    let mut expected = header(DESKTOP_LAYER_STREAM_LEN);
    expected.extend_from_slice(&[9, 0, 0, 0]);
    expected.extend_from_slice(&[0; DESKTOP_LAYER_STREAM_LEN - 4]);
    assert_eq!(bytes, expected);
    assert_eq!(decode_message(&bytes).unwrap().message, message);
}

#[test]
fn layer_stream_needs_v010() {
    let message = Message::DesktopLayerStream(running());
    assert!(encode(v(9), message).is_err());
    let mut bytes = encode(V10, message).unwrap();
    bytes[6..8].copy_from_slice(&9_u16.to_le_bytes());
    assert!(decode_message(&bytes).is_err());
}

#[test]
fn invalid_layer_streams_are_rejected_both_ways() {
    let base = running();
    let config = base.stream.unwrap();
    for (bad, field) in [
        (
            DesktopLayerConfig {
                config_revision: 0,
                ..config
            },
            "desktop_layer_stream.config_revision",
        ),
        (
            DesktopLayerConfig {
                codec: CodecId::SYNTHETIC_LAB,
                ..config
            },
            "desktop_layer_stream.codec",
        ),
        (
            DesktopLayerConfig {
                width: 1921,
                ..config
            },
            "desktop_layer_stream.size",
        ),
        (
            DesktopLayerConfig {
                height: 32,
                ..config
            },
            "desktop_layer_stream.size",
        ),
        (
            DesktopLayerConfig {
                width: 4_098,
                ..config
            },
            "desktop_layer_stream.size",
        ),
        (
            DesktopLayerConfig {
                source_id: 0,
                ..config
            },
            "desktop_layer_stream.source_id",
        ),
    ] {
        let message = Message::DesktopLayerStream(DesktopLayerStream {
            stream: Some(bad),
            ..base
        });
        assert_eq!(encode(V10, message), Err(EncodeError::InvalidField(field)));
    }

    let good = encode(V10, Message::DesktopLayerStream(base)).unwrap();
    let payload = HEADER_LEN;
    // Nonzero reserved byte.
    let mut bytes = good.clone();
    bytes[payload + 21] = 1;
    assert_eq!(
        decode_message(&bytes),
        Err(DecodeError::InvalidField("desktop_layer_stream.reserved"))
    );
    // Zero stream ID with leftover fields is not a clean stop.
    let mut bytes = good.clone();
    bytes[payload + 4..payload + 8].copy_from_slice(&[0; 4]);
    assert_eq!(
        decode_message(&bytes),
        Err(DecodeError::InvalidField("desktop_layer_stream.stopped"))
    );
    // Odd height.
    let mut bytes = good;
    bytes[payload + 24..payload + 26].copy_from_slice(&1081_u16.to_le_bytes());
    assert_eq!(
        decode_message(&bytes),
        Err(DecodeError::InvalidField("desktop_layer_stream.size"))
    );
}

#[test]
fn layer_stream_requires_the_capability() {
    let message = Message::DesktopLayerStream(running());
    let layer = CapabilityFlags::DESKTOP_LAYER_V1;
    assert!(message_permitted(V10, layer, &message));
    assert!(!message_permitted(
        V10,
        CapabilityFlags::DESKTOP_OVERLAY_V1,
        &message
    ));
    assert!(!message_permitted(v(9), layer, &message));
}

#[test]
fn desktop_settings_ranges_are_stable() {
    assert_eq!(DESKTOP_RESOLUTION_HEIGHTS, [None, Some(900), Some(720), Some(540)]);
    assert_eq!(DESKTOP_RESOLUTION_RANGE, SettingRange::Enum { options: 4 });
    assert_eq!(
        DESKTOP_BITRATE_RANGE,
        SettingRange::U32 {
            minimum: 2_000,
            maximum: 50_000,
            step: 1_000
        }
    );
    assert_eq!(DESKTOP_BITRATE_DEFAULT_KBPS, 20_000);
}
