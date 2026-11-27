//! v0.9 wire contract (RFC-0008): fixed byte vectors, version and capability
//! gating, and header/size validation for bidirectional `AudioPacket`
//! (`AUDIO_V1` downlink and `MIC_V1` uplink) plus settings 18–21.

use snail_core::SessionId;
use snail_protocol::{
    audio_payload_len_checked, decode_message, encode_message, message_permitted, AudioCodecId,
    AudioDirection, AudioPacket, CapabilityFlags, DecodeError, EncodeError, Envelope, Message,
    MessageType, ProtocolVersion, Sequence, SettingApply, SettingDescriptor, SettingId,
    SettingValue, SettingsSnapshot, StreamId, WireList, AUDIO_MINOR, AUDIO_PACKET_HEADER_LEN,
    AUDIO_VOLUME_DEFAULT_PERCENT, AUDIO_VOLUME_RANGE, DEFAULT_AUDIO_FRAME_SAMPLES,
    DEFAULT_AUDIO_SAMPLE_RATE_HZ, HEADER_LEN, LAN_DATAGRAM_BYTES, MAX_AUDIO_FRAME_SAMPLES,
    MAX_AUDIO_PACKET_PAYLOAD_BYTES, MAX_AUDIO_PAYLOAD_BYTES, MIC_GAIN_DEFAULT_PERCENT,
    MIC_GAIN_RANGE, MIN_AUDIO_FRAME_SAMPLES, PROTOCOL_MAJOR, PROTOCOL_MINOR,
};

const SESSION: SessionId = SessionId::new(0x0011_2233_4455_6677_8899_aabb_ccdd_eeff);
const SESSION_BYTES: [u8; 16] = [
    0xff, 0xee, 0xdd, 0xcc, 0xbb, 0xaa, 0x99, 0x88, 0x77, 0x66, 0x55, 0x44, 0x33, 0x22, 0x11, 0x00,
];

const fn v(minor: u16) -> ProtocolVersion {
    ProtocolVersion::new(PROTOCOL_MAJOR, minor)
}

const V09: ProtocolVersion = v(9);

/// 48 samples of stereo 16-bit PCM (192 bytes = 1 ms at 48 kHz).
const STEREO_1MS_PCM: [u8; 192] = [0x2a; 192];

/// 240 samples of mono 16-bit PCM (480 bytes = 5 ms at 48 kHz).
const MONO_5MS_PCM: [u8; 480] = [0x7f; 480];

fn downlink_packet() -> AudioPacket<'static> {
    AudioPacket {
        sequence: Sequence::new(100),
        stream_id: StreamId::new(3).unwrap(),
        direction: AudioDirection::Downlink,
        codec: AudioCodecId::PcmS16Le,
        channels: 2,
        sample_rate_hz: DEFAULT_AUDIO_SAMPLE_RATE_HZ,
        frame_samples: MIN_AUDIO_FRAME_SAMPLES,
        payload: &STEREO_1MS_PCM,
    }
}

fn uplink_mic_packet() -> AudioPacket<'static> {
    AudioPacket {
        sequence: Sequence::new(200),
        stream_id: StreamId::new(3).unwrap(),
        direction: AudioDirection::UplinkMic,
        codec: AudioCodecId::PcmS16Le,
        channels: 1,
        sample_rate_hz: DEFAULT_AUDIO_SAMPLE_RATE_HZ,
        frame_samples: DEFAULT_AUDIO_FRAME_SAMPLES,
        payload: &MONO_5MS_PCM,
    }
}

#[rustfmt::skip]
const DOWNLINK_HEADER: [u8; AUDIO_PACKET_HEADER_LEN] = [
    0x64, 0x00, 0x00, 0x00, // sequence 100
    0x03, 0x00, 0x00, 0x00, // stream_id 3
    0x00, // direction Downlink
    0x01, // codec PcmS16Le
    0x02, // channels 2 (stereo)
    0x00, // reserved
    0x80, 0xbb, // sample_rate_hz 48000
    0x30, 0x00, // frame_samples 48
];

fn envelope(version: ProtocolVersion, message: Message<'_>) -> Envelope<'_> {
    Envelope {
        version,
        session_id: SESSION,
        message,
    }
}

fn wire(minor: u16, tag: u8, payload: &[u8]) -> Vec<u8> {
    let mut bytes = Vec::new();
    bytes.extend_from_slice(b"SNXR");
    bytes.extend_from_slice(&PROTOCOL_MAJOR.to_le_bytes());
    bytes.extend_from_slice(&minor.to_le_bytes());
    bytes.extend_from_slice(&[tag, 0, 0, 0]);
    bytes.extend_from_slice(&u32::try_from(payload.len()).unwrap().to_le_bytes());
    bytes.extend_from_slice(&SESSION_BYTES);
    bytes.extend_from_slice(payload);
    bytes
}

fn encode(envelope: &Envelope<'_>) -> Result<Vec<u8>, EncodeError> {
    let mut buffer = vec![0_u8; LAN_DATAGRAM_BYTES];
    let written = encode_message(envelope, &mut buffer)?;
    buffer.truncate(written);
    Ok(buffer)
}

fn header_bytes(packet: &AudioPacket<'_>) -> [u8; AUDIO_PACKET_HEADER_LEN] {
    let mut bytes = [0_u8; AUDIO_PACKET_HEADER_LEN];
    bytes[0..4].copy_from_slice(&packet.sequence.get().to_le_bytes());
    bytes[4..8].copy_from_slice(&packet.stream_id.get().to_le_bytes());
    bytes[8] = packet.direction as u8;
    bytes[9] = packet.codec as u8;
    bytes[10] = packet.channels;
    bytes[12..14].copy_from_slice(&packet.sample_rate_hz.to_le_bytes());
    bytes[14..16].copy_from_slice(&packet.frame_samples.to_le_bytes());
    bytes
}

#[test]
fn v09_constants_are_stable() {
    const { assert!(PROTOCOL_MINOR > AUDIO_MINOR) };
    assert_eq!(AUDIO_MINOR, 9);
    assert_eq!(MessageType::AudioPacket as u8, 31);
    assert_eq!(CapabilityFlags::AUDIO_V1.bits(), 1 << 10);
    assert_eq!(CapabilityFlags::MIC_V1.bits(), 1 << 11);
}

#[test]
fn audio_packet_sizes_match_rfc_0008_and_fit_lan_datagram() {
    assert_eq!(AUDIO_PACKET_HEADER_LEN, 16);
    assert_eq!(MAX_AUDIO_FRAME_SAMPLES, 340);
    assert_eq!(MAX_AUDIO_PAYLOAD_BYTES, 1_360);
    assert_eq!(MAX_AUDIO_PACKET_PAYLOAD_BYTES, 1_376);
    const {
        assert!(HEADER_LEN + MAX_AUDIO_PACKET_PAYLOAD_BYTES <= LAN_DATAGRAM_BYTES);
    }
    assert_eq!(
        audio_payload_len_checked(AudioCodecId::PcmS16Le, 2, 240),
        Some(960)
    );
    assert_eq!(
        audio_payload_len_checked(AudioCodecId::PcmS16Le, 1, 240),
        Some(480)
    );
    assert_eq!(header_bytes(&downlink_packet()), DOWNLINK_HEADER);
}

#[test]
fn audio_packet_round_trips_and_matches_golden_bytes() {
    let mut expected_payload = DOWNLINK_HEADER.to_vec();
    expected_payload.extend_from_slice(&STEREO_1MS_PCM);
    let expected = wire(9, 31, &expected_payload);

    let original = envelope(V09, Message::AudioPacket(downlink_packet()));
    assert_eq!(encode(&original).as_deref(), Ok(expected.as_slice()));
    assert_eq!(decode_message(&expected), Ok(original));

    for packet in [downlink_packet(), uplink_mic_packet()] {
        let env = envelope(V09, Message::AudioPacket(packet));
        let bytes = encode(&env).expect("valid audio packet encodes");
        assert_eq!(decode_message(&bytes), Ok(env));
        for cut in HEADER_LEN..bytes.len() {
            let mut truncated = bytes[..cut].to_vec();
            let payload_len = u32::try_from(cut - HEADER_LEN).unwrap();
            truncated[12..16].copy_from_slice(&payload_len.to_le_bytes());
            assert!(matches!(
                decode_message(&truncated),
                Err(DecodeError::Truncated { .. })
            ));
        }
    }
}

#[test]
fn audio_packet_permission_distinguishes_downlink_and_uplink_mic() {
    let downlink = Message::AudioPacket(downlink_packet());
    let uplink = Message::AudioPacket(uplink_mic_packet());

    assert!(message_permitted(V09, CapabilityFlags::AUDIO_V1, &downlink));
    assert!(!message_permitted(V09, CapabilityFlags::MIC_V1, &downlink));
    assert!(message_permitted(V09, CapabilityFlags::MIC_V1, &uplink));
    assert!(!message_permitted(V09, CapabilityFlags::AUDIO_V1, &uplink));

    let both = CapabilityFlags::AUDIO_V1.union(CapabilityFlags::MIC_V1);
    assert!(message_permitted(V09, both, &downlink));
    assert!(message_permitted(V09, both, &uplink));

    for minor in [5, 6, 7, 8] {
        assert!(!message_permitted(v(minor), both, &downlink));
        assert!(!message_permitted(v(minor), both, &uplink));
        assert_eq!(
            encode(&envelope(v(minor), downlink)),
            Err(EncodeError::UnsupportedVersion(v(minor)))
        );
    }
}

#[test]
fn audio_packet_validates_channels_rate_frame_samples_and_payload_length() {
    let base = downlink_packet();
    for channels in [0, 3, 255] {
        let bad = AudioPacket { channels, ..base };
        assert_eq!(
            encode(&envelope(V09, Message::AudioPacket(bad))),
            Err(EncodeError::InvalidField("audio_packet.channels"))
        );
    }
    for sample_rate_hz in [0, 44_100, 47_999, 48_001] {
        let bad = AudioPacket {
            sample_rate_hz,
            ..base
        };
        assert_eq!(
            encode(&envelope(V09, Message::AudioPacket(bad))),
            Err(EncodeError::InvalidField("audio_packet.sample_rate_hz"))
        );
    }
    for frame_samples in [0, 47, 341, 1_000] {
        let bad = AudioPacket {
            frame_samples,
            ..base
        };
        assert_eq!(
            encode(&envelope(V09, Message::AudioPacket(bad))),
            Err(EncodeError::InvalidField("audio_packet.frame_samples"))
        );
    }
    let bad_payload = AudioPacket {
        payload: &STEREO_1MS_PCM[..190],
        ..base
    };
    assert_eq!(
        encode(&envelope(V09, Message::AudioPacket(bad_payload))),
        Err(EncodeError::InvalidField("audio_packet.payload"))
    );

    // Decoder rejects unknown direction, codec, and nonzero reserved byte.
    let mut raw_payload = DOWNLINK_HEADER.to_vec();
    raw_payload.extend_from_slice(&STEREO_1MS_PCM);
    for (offset, val, field) in [
        (4, 0, "stream_id"),
        (8, 2, "audio_packet.direction"),
        (9, 0, "audio_packet.codec"),
        (9, 2, "audio_packet.codec"),
        (11, 1, "audio_packet.reserved"),
    ] {
        let mut mutated = raw_payload.clone();
        if offset == 4 {
            mutated[4..8].fill(0);
        } else {
            mutated[offset] = val;
        }
        assert_eq!(
            decode_message(&wire(9, 31, &mutated)),
            Err(DecodeError::InvalidField(field))
        );
    }
}

#[test]
fn audio_settings_travel_in_settings_snapshot() {
    let settings = [
        SettingDescriptor {
            id: SettingId::AUDIO_ENABLED,
            value: SettingValue::Bool(true),
            range: snail_protocol::SettingRange::Bool,
            apply: SettingApply::Live,
        },
        SettingDescriptor {
            id: SettingId::AUDIO_VOLUME_PERCENT,
            value: SettingValue::U32(AUDIO_VOLUME_DEFAULT_PERCENT),
            range: AUDIO_VOLUME_RANGE,
            apply: SettingApply::Live,
        },
        SettingDescriptor {
            id: SettingId::MIC_ENABLED,
            value: SettingValue::Bool(true),
            range: snail_protocol::SettingRange::Bool,
            apply: SettingApply::Live,
        },
        SettingDescriptor {
            id: SettingId::MIC_GAIN_PERCENT,
            value: SettingValue::U32(MIC_GAIN_DEFAULT_PERCENT),
            range: MIC_GAIN_RANGE,
            apply: SettingApply::Live,
        },
    ];
    assert_eq!(
        [
            SettingId::AUDIO_ENABLED.get(),
            SettingId::AUDIO_VOLUME_PERCENT.get(),
            SettingId::MIC_ENABLED.get(),
            SettingId::MIC_GAIN_PERCENT.get(),
        ],
        [18, 19, 20, 21]
    );
    let snapshot = Message::SettingsSnapshot(SettingsSnapshot {
        sequence: Sequence::new(5),
        revision: 3,
        settings: WireList::new(&settings),
    });
    let bytes = encode(&envelope(V09, snapshot)).unwrap();
    assert_eq!(decode_message(&bytes), Ok(envelope(V09, snapshot)));
}

#[test]
fn desktop_overlay_v09_fixed_bytes_roundtrip_and_capability_gating() {
    let overlay = snail_protocol::DesktopOverlay {
        sequence: Sequence::new(42),
        source_id: 7,
        visible: true,
        position: [0.5, 1.5, -1.25],
        orientation: [0.0, 0.0, 0.0, 1.0],
        size: [1.5, 0.75],
    };
    let msg = Message::DesktopOverlay(overlay);
    assert_eq!(MessageType::DesktopOverlay as u8, 32);
    assert_eq!(CapabilityFlags::DESKTOP_OVERLAY_V1.bits(), 1 << 12);
    assert!(!message_permitted(
        v(8),
        CapabilityFlags::DESKTOP_OVERLAY_V1,
        &msg
    ));
    assert!(!message_permitted(V09, CapabilityFlags::DESKTOP_V1, &msg));
    assert!(!message_permitted(V09, CapabilityFlags::AUDIO_V1, &msg));
    assert!(message_permitted(
        V09,
        CapabilityFlags::DESKTOP_OVERLAY_V1,
        &msg
    ));

    let bytes = encode(&envelope(V09, msg)).unwrap();
    assert_eq!(bytes.len(), HEADER_LEN + snail_protocol::DESKTOP_OVERLAY_LEN);
    // Fixed byte-vector check for the 45-byte DesktopOverlay payload (tag 32 in v0.9).
    assert_eq!(bytes[8], 32);
    #[rustfmt::skip]
    let expected_payload: [u8; 45] = [
        42, 0, 0, 0, // sequence = 42
        7, 0, 0, 0,  // source_id = 7
        1,           // visible = true
        0x00, 0x00, 0x00, 0x3f, // pos.x = 0.5
        0x00, 0x00, 0xc0, 0x3f, // pos.y = 1.5
        0x00, 0x00, 0xa0, 0xbf, // pos.z = -1.25
        0x00, 0x00, 0x00, 0x00, // ori.x = 0.0
        0x00, 0x00, 0x00, 0x00, // ori.y = 0.0
        0x00, 0x00, 0x00, 0x00, // ori.z = 0.0
        0x00, 0x00, 0x80, 0x3f, // ori.w = 1.0
        0x00, 0x00, 0xc0, 0x3f, // size.w = 1.5
        0x00, 0x00, 0x40, 0x3f, // size.h = 0.75
    ];
    assert_eq!(&bytes[HEADER_LEN..], &expected_payload);
    assert_eq!(decode_message(&bytes), Ok(envelope(V09, msg)));

    // Rejects v0.8 encoding of v0.9 DesktopOverlay.
    assert!(encode(&envelope(v(8), msg)).is_err());

    // Rejects non-unit quaternion when visible.
    let bad_quat = snail_protocol::DesktopOverlay {
        orientation: [0.0, 0.0, 0.0, 2.0],
        ..overlay
    };
    assert!(encode(&envelope(V09, Message::DesktopOverlay(bad_quat))).is_err());

    // Rejects zero size when visible.
    let bad_size = snail_protocol::DesktopOverlay {
        size: [0.0, 0.8],
        ..overlay
    };
    assert!(encode(&envelope(V09, Message::DesktopOverlay(bad_size))).is_err());
}
