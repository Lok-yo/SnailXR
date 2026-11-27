//! v0.7 wire contract (RFC-0006): fixed byte vectors, version gating and list
//! validation for settings, desktop source, pointer and pairing messages, and
//! the `StreamStart` content suffix.

use snail_core::FrameId;
use snail_core::{SessionId, StreamConfiguration};
use snail_protocol::{
    capability_negotiated, decode_message, encode_message, message_permitted, CapabilityFlags,
    CodecId, DecodeError, EncodeError, Envelope, Message, PairingChallenge, PairingResponse,
    PointerButton, PointerButtonId, PointerMotion, PointerScroll, ProtocolVersion, RejectReason,
    Sequence, SettingApply, SettingDescriptor, SettingEntry, SettingId, SettingOutcome,
    SettingRange, SettingResult, SettingValue, SettingsQuery, SettingsResult, SettingsSnapshot,
    SettingsUpdate, Source, SourceKind, SourceList, SourceSelect, StreamContent, StreamId,
    StreamProtocolConfiguration, StreamStart, ViewLayout, WireList, HEADER_LEN,
    MAX_RELIABLE_MESSAGE_BYTES, MAX_SETTINGS_SNAPSHOT_PAYLOAD_BYTES, MAX_SNAPSHOT_SETTINGS,
    MAX_SOURCES, MAX_SOURCE_LIST_PAYLOAD_BYTES, MAX_SOURCE_NAME_BYTES, MAX_UPDATE_SETTINGS,
    PROTOCOL_MAJOR, PROTOCOL_MINOR, SETTINGS_DESKTOP_MINOR,
};

const SESSION: SessionId = SessionId::new(0x0011_2233_4455_6677_8899_aabb_ccdd_eeff);
const SESSION_BYTES: [u8; 16] = [
    0xff, 0xee, 0xdd, 0xcc, 0xbb, 0xaa, 0x99, 0x88, 0x77, 0x66, 0x55, 0x44, 0x33, 0x22, 0x11, 0x00,
];

const fn v(minor: u16) -> ProtocolVersion {
    ProtocolVersion::new(PROTOCOL_MAJOR, minor)
}

const V06: ProtocolVersion = v(6);
const V07: ProtocolVersion = v(7);

const SNAPSHOT_SETTINGS: [SettingDescriptor; 2] = [
    SettingDescriptor {
        id: SettingId::BITRATE_KBPS,
        value: SettingValue::U32(50_000),
        range: SettingRange::U32 {
            minimum: 1_000,
            maximum: 100_000,
            step: 500,
        },
        apply: SettingApply::Live,
    },
    SettingDescriptor {
        id: SettingId::CODEC,
        value: SettingValue::Enum(2),
        range: SettingRange::Enum { options: 3 },
        apply: SettingApply::NextLaunch,
    },
];

const UPDATE_CHANGES: [SettingEntry; 2] = [
    SettingEntry {
        id: SettingId::BITRATE_KBPS,
        value: SettingValue::U32(60_000),
    },
    SettingEntry {
        id: SettingId::ABR,
        value: SettingValue::Bool(false),
    },
];

const RESULTS: [SettingResult; 2] = [
    SettingResult {
        id: SettingId::BITRATE_KBPS,
        outcome: SettingOutcome::Applied,
    },
    SettingResult {
        id: SettingId::ABR,
        outcome: SettingOutcome::Rejected(RejectReason::Conflict),
    },
];

const SOURCES: [Source<'static>; 1] = [Source {
    id: 1,
    kind: SourceKind::Monitor,
    width: 2_560,
    height: 1_440,
    refresh_millihz: 60_000,
    name: "DP-1",
}];

fn messages() -> [Message<'static>; 11] {
    [
        Message::SettingsQuery(SettingsQuery {
            sequence: Sequence::new(19),
        }),
        Message::SettingsSnapshot(SettingsSnapshot {
            sequence: Sequence::new(20),
            revision: 7,
            settings: WireList::new(&SNAPSHOT_SETTINGS),
        }),
        Message::SettingsUpdate(SettingsUpdate {
            sequence: Sequence::new(21),
            base_revision: 7,
            changes: WireList::new(&UPDATE_CHANGES),
        }),
        Message::SettingsResult(SettingsResult {
            sequence: Sequence::new(22),
            update_sequence: Sequence::new(21),
            revision: 8,
            results: WireList::new(&RESULTS),
        }),
        Message::SourceList(SourceList {
            sequence: Sequence::new(23),
            sources: WireList::new(&SOURCES),
        }),
        Message::SourceSelect(SourceSelect {
            sequence: Sequence::new(24),
            source_id: 1,
        }),
        Message::PointerMotion(PointerMotion {
            sequence: Sequence::new(25),
            source_id: 1,
            u: 0.5,
            v: 0.25,
        }),
        Message::PointerButton(PointerButton {
            sequence: Sequence::new(26),
            button: PointerButtonId::Right,
            pressed: true,
        }),
        Message::PointerScroll(PointerScroll {
            sequence: Sequence::new(27),
            dx: 0.0,
            dy: -1.0,
        }),
        Message::PairingChallenge(PairingChallenge {
            sequence: Sequence::new(28),
            nonce: [0x11; 16],
            server_id: [0x22; 16],
        }),
        Message::PairingResponse(PairingResponse {
            sequence: Sequence::new(29),
            client_id: [0x33; 16],
            mac: [0x44; 32],
        }),
    ]
}

fn envelope(version: ProtocolVersion, message: Message<'_>) -> Envelope<'_> {
    Envelope {
        version,
        session_id: SESSION,
        message,
    }
}

/// Builds the expected bytes by hand: envelope (see `WIRE_FORMAT.md`) + payload.
fn wire(minor: u16, tag: u8, flags: u8, payload: &[u8]) -> Vec<u8> {
    let mut bytes = Vec::new();
    bytes.extend_from_slice(b"SNXR");
    bytes.extend_from_slice(&PROTOCOL_MAJOR.to_le_bytes());
    bytes.extend_from_slice(&minor.to_le_bytes());
    bytes.extend_from_slice(&[tag, flags, 0, 0]);
    bytes.extend_from_slice(&u32::try_from(payload.len()).unwrap().to_le_bytes());
    bytes.extend_from_slice(&SESSION_BYTES);
    bytes.extend_from_slice(payload);
    bytes
}

fn encode(envelope: &Envelope<'_>) -> Result<Vec<u8>, EncodeError> {
    let mut buffer = vec![0_u8; MAX_RELIABLE_MESSAGE_BYTES];
    let written = encode_message(envelope, &mut buffer)?;
    buffer.truncate(written);
    Ok(buffer)
}

fn assert_golden(original: Envelope<'_>, expected: &[u8]) {
    assert_eq!(encode(&original).as_deref(), Ok(expected), "{original:?}");
    assert_eq!(decode_message(expected), Ok(original));
}

fn stream_start(content: StreamContent) -> StreamStart {
    StreamStart {
        sequence: Sequence::new(7),
        stream_id: StreamId::new(9).unwrap(),
        config_revision: 3,
        initial_frame_id: FrameId::new(40),
        configuration: StreamProtocolConfiguration {
            stream: StreamConfiguration::new(2_560, 1_440, 60_000, 20_000_000).unwrap(),
            codec: CodecId::AVC,
            view_layout: ViewLayout::Mono,
        },
        content,
    }
}

/// `StreamStart` body shared by every minor: 42 bytes.
const STREAM_START_LEGACY: [u8; 42] = [
    0x07, 0x00, 0x00, 0x00, // control sequence
    0x09, 0x00, 0x00, 0x00, // stream ID
    0x03, 0x00, 0x00, 0x00, // config revision
    0x28, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // initial frame ID 40
    0x01, 0x00, // AVC, mono
    0x00, 0x0a, 0x00, 0x00, // width 2560
    0xa0, 0x05, 0x00, 0x00, // height 1440
    0x60, 0xea, 0x00, 0x00, // 60000 mHz
    0x00, 0x2d, 0x31, 0x01, 0x00, 0x00, 0x00, 0x00, // 20 Mbps
];

#[test]
fn every_v07_message_round_trips_and_rejects_truncation() {
    for message in messages() {
        let original = envelope(V07, message);
        let bytes = encode(&original).expect("sample message encodes");
        assert_eq!(decode_message(&bytes), Ok(original));
        assert!(matches!(
            decode_message(&bytes[..bytes.len() - 1]),
            Err(DecodeError::Truncated { .. })
        ));
    }
}

#[test]
fn settings_messages_have_stable_byte_vectors() {
    let [query, snapshot, update, result, ..] = messages();
    assert_golden(
        envelope(V07, query),
        &wire(7, 18, 0, &[0x13, 0x00, 0x00, 0x00]),
    );

    #[rustfmt::skip]
    let snapshot_payload = [
        0x14, 0x00, 0x00, 0x00, // sequence 20
        0x07, 0x00, 0x00, 0x00, // revision 7
        0x02, // two settings
        0x01, 0x00, 0x01, 0x00, // id 1 (bitrate), U32, Live
        0x50, 0xc3, 0x00, 0x00, // value 50000 kbps
        0xe8, 0x03, 0x00, 0x00, // minimum 1000
        0xa0, 0x86, 0x01, 0x00, // maximum 100000
        0xf4, 0x01, 0x00, 0x00, // step 500
        0x06, 0x00, 0x03, 0x03, // id 6 (codec), Enum, NextLaunch
        0x02, 0x00, 0x00, 0x00, // value 2 (HEVC)
        0x03, 0x00, 0x00, 0x00, // three options
        0x00, 0x00, 0x00, 0x00, // unused
        0x00, 0x00, 0x00, 0x00, // unused
    ];
    assert_golden(envelope(V07, snapshot), &wire(7, 19, 0, &snapshot_payload));

    #[rustfmt::skip]
    let update_payload = [
        0x15, 0x00, 0x00, 0x00, // sequence 21
        0x07, 0x00, 0x00, 0x00, // base revision 7
        0x02, // two changes
        0x01, 0x00, 0x01, 0x60, 0xea, 0x00, 0x00, // bitrate U32 60000
        0x07, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // ABR Bool false
    ];
    assert_golden(envelope(V07, update), &wire(7, 20, 0, &update_payload));

    #[rustfmt::skip]
    let result_payload = [
        0x16, 0x00, 0x00, 0x00, // sequence 22
        0x15, 0x00, 0x00, 0x00, // answers update 21
        0x08, 0x00, 0x00, 0x00, // revision 8
        0x02, // two results
        0x01, 0x00, 0x00, 0x00, // bitrate: Applied
        0x07, 0x00, 0x01, 0x03, // ABR: Rejected(Conflict)
    ];
    assert_golden(envelope(V07, result), &wire(7, 21, 0, &result_payload));
}

#[test]
fn desktop_pointer_and_pairing_messages_have_stable_byte_vectors() {
    let [_, _, _, _, list, select, motion, button, scroll, challenge, response] = messages();

    #[rustfmt::skip]
    let list_payload = [
        0x17, 0x00, 0x00, 0x00, // sequence 23
        0x01, // one source
        0x01, 0x00, 0x00, 0x00, // id 1
        0x00, // Monitor
        0x00, 0x0a, 0x00, 0x00, // 2560
        0xa0, 0x05, 0x00, 0x00, // 1440
        0x60, 0xea, 0x00, 0x00, // 60000 mHz
        0x04, b'D', b'P', b'-', b'1', // name
    ];
    assert_golden(envelope(V07, list), &wire(7, 22, 0, &list_payload));
    assert_golden(
        envelope(V07, select),
        &wire(7, 23, 0, &[0x18, 0, 0, 0, 0x01, 0, 0, 0]),
    );
    #[rustfmt::skip]
    let motion_payload = [
        0x19, 0x00, 0x00, 0x00, // sequence 25
        0x01, 0x00, 0x00, 0x00, // source 1
        0x00, 0x00, 0x00, 0x3f, // u 0.5
        0x00, 0x00, 0x80, 0x3e, // v 0.25
    ];
    assert_golden(envelope(V07, motion), &wire(7, 24, 0, &motion_payload));
    assert_golden(
        envelope(V07, button),
        &wire(7, 25, 0, &[0x1a, 0, 0, 0, 0x01, 0x01]),
    );
    #[rustfmt::skip]
    let scroll_payload = [
        0x1b, 0x00, 0x00, 0x00, // sequence 27
        0x00, 0x00, 0x00, 0x00, // dx 0
        0x00, 0x00, 0x80, 0xbf, // dy -1
    ];
    assert_golden(envelope(V07, scroll), &wire(7, 26, 0, &scroll_payload));

    let mut challenge_payload = vec![0x1c, 0, 0, 0];
    challenge_payload.extend_from_slice(&[0x11; 16]);
    challenge_payload.extend_from_slice(&[0x22; 16]);
    assert_golden(
        envelope(V07, challenge),
        &wire(7, 27, 0, &challenge_payload),
    );
    let mut response_payload = vec![0x1d, 0, 0, 0];
    response_payload.extend_from_slice(&[0x33; 16]);
    response_payload.extend_from_slice(&[0x44; 32]);
    assert_golden(envelope(V07, response), &wire(7, 28, 0, &response_payload));
}

#[test]
fn stream_start_content_suffix_exists_only_from_v07() {
    let immersive = Message::StreamStart(stream_start(StreamContent::Immersive));
    let desktop = Message::StreamStart(stream_start(StreamContent::Desktop { source_id: 1 }));

    // v0.6: the 42-byte body, no flag. Older minors cannot express desktop.
    assert_golden(
        envelope(V06, immersive),
        &wire(6, 8, 0, &STREAM_START_LEGACY),
    );
    assert_eq!(
        encode(&envelope(V06, desktop)),
        Err(EncodeError::InvalidField("stream_start.content"))
    );

    // v0.7: content u8 + source u32 appended, mandatory-suffix flag set.
    let mut payload = STREAM_START_LEGACY.to_vec();
    payload.extend_from_slice(&[0x00, 0, 0, 0, 0]);
    assert_golden(envelope(V07, immersive), &wire(7, 8, 1, &payload));
    let mut payload = STREAM_START_LEGACY.to_vec();
    payload.extend_from_slice(&[0x01, 0x01, 0, 0, 0]);
    assert_golden(envelope(V07, desktop), &wire(7, 8, 1, &payload));

    // Without the flag, or with a malformed suffix, v0.7 input is rejected.
    assert_eq!(
        decode_message(&wire(7, 8, 0, &payload)),
        Err(DecodeError::InvalidHeaderFlags(0))
    );
    for bad_suffix in [[0x00, 1, 0, 0, 0], [0x01, 0, 0, 0, 0], [0x02, 1, 0, 0, 0]] {
        let mut payload = STREAM_START_LEGACY.to_vec();
        payload.extend_from_slice(&bad_suffix);
        assert_eq!(
            decode_message(&wire(7, 8, 1, &payload)),
            Err(DecodeError::InvalidField("stream_start.content")),
            "{bad_suffix:?}"
        );
    }
    assert_eq!(
        encode(&envelope(
            V07,
            Message::StreamStart(stream_start(StreamContent::Desktop { source_id: 0 }))
        )),
        Err(EncodeError::InvalidField("stream_start.content"))
    );
}

#[test]
fn v07_messages_need_a_v07_session() {
    for message in messages() {
        for minor in [5, 6] {
            assert_eq!(
                encode(&envelope(v(minor), message)),
                Err(EncodeError::UnsupportedVersion(v(minor))),
                "{message:?}"
            );
            let mut bytes = encode(&envelope(V07, message)).unwrap();
            bytes[6..8].copy_from_slice(&minor.to_le_bytes());
            assert_eq!(
                decode_message(&bytes),
                Err(DecodeError::UnsupportedMinor(minor))
            );
        }
    }
}

#[test]
fn permission_needs_the_minor_and_the_capability() {
    let all = CapabilityFlags::SETTINGS_V1
        .union(CapabilityFlags::DESKTOP_V1)
        .union(CapabilityFlags::POINTER_V1)
        .union(CapabilityFlags::PAIRING_V1);
    for message in messages() {
        assert!(message_permitted(V07, all, &message), "{message:?}");
        assert!(!message_permitted(V06, all, &message), "{message:?}");
        assert!(
            !message_permitted(V07, CapabilityFlags::NONE, &message),
            "{message:?}"
        );
    }
    let [query, _, _, _, list, _, motion, _, _, challenge, _] = messages();
    let only =
        |flag: CapabilityFlags| (flag, CapabilityFlags::from_bits(all.bits() & !flag.bits()));
    for (message, flag) in [
        (query, CapabilityFlags::SETTINGS_V1),
        (list, CapabilityFlags::DESKTOP_V1),
        (motion, CapabilityFlags::POINTER_V1),
        (challenge, CapabilityFlags::PAIRING_V1),
    ] {
        let (flag, others) = only(flag);
        assert!(message_permitted(V07, flag, &message));
        assert!(!message_permitted(V07, others, &message));
    }

    // Old messages need nothing new; desktop content needs DESKTOP_V1.
    let immersive = Message::StreamStart(stream_start(StreamContent::Immersive));
    let desktop = Message::StreamStart(stream_start(StreamContent::Desktop { source_id: 1 }));
    for minor in [5, 6, 7] {
        assert!(message_permitted(
            v(minor),
            CapabilityFlags::NONE,
            &immersive
        ));
    }
    assert!(!message_permitted(V07, CapabilityFlags::NONE, &desktop));
    assert!(message_permitted(
        V07,
        CapabilityFlags::DESKTOP_V1,
        &desktop
    ));
    assert!(!message_permitted(
        V06,
        CapabilityFlags::DESKTOP_V1,
        &desktop
    ));

    // Unknown bits never count as negotiated.
    let unknown = CapabilityFlags::from_bits(1 << 40);
    assert!(!capability_negotiated(V07, unknown, unknown));
}

#[test]
fn lists_enforce_counts_uniqueness_and_ranges() {
    let mut bytes = encode(&envelope(V07, messages()[1])).unwrap();
    // Second setting: id at offset 9 + 20 of the payload. Repeat the first id.
    let second_id = HEADER_LEN + 9 + 20;
    bytes[second_id] = 0x01;
    assert_eq!(
        decode_message(&bytes),
        Err(DecodeError::InvalidField("settings_snapshot.id"))
    );

    let duplicate = [UPDATE_CHANGES[0], UPDATE_CHANGES[0]];
    let update = |changes| {
        Message::SettingsUpdate(SettingsUpdate {
            sequence: Sequence::new(1),
            base_revision: 1,
            changes,
        })
    };
    assert_eq!(
        encode(&envelope(V07, update(WireList::new(&duplicate)))),
        Err(EncodeError::InvalidField("settings_update.id"))
    );
    assert_eq!(
        encode(&envelope(V07, update(WireList::new(&[])))),
        Err(EncodeError::InvalidField("settings_update.changes"))
    );
    let too_many = [UPDATE_CHANGES[0]; MAX_UPDATE_SETTINGS + 1];
    assert_eq!(
        encode(&envelope(V07, update(WireList::new(&too_many)))),
        Err(EncodeError::InvalidField("settings_update.changes"))
    );
    let nan = [SettingEntry {
        id: SettingId::RENDER_SCALE_PERCENT,
        value: SettingValue::F32(f32::NAN),
    }];
    assert_eq!(
        encode(&envelope(V07, update(WireList::new(&nan)))),
        Err(EncodeError::InvalidField("settings_update.value"))
    );

    // A snapshot value must lie inside its own range.
    let outside = [SettingDescriptor {
        value: SettingValue::U32(200_000),
        ..SNAPSHOT_SETTINGS[0]
    }];
    let snapshot = Message::SettingsSnapshot(SettingsSnapshot {
        sequence: Sequence::new(1),
        revision: 1,
        settings: WireList::new(&outside),
    });
    assert_eq!(
        encode(&envelope(V07, snapshot)),
        Err(EncodeError::InvalidField("settings_snapshot.setting"))
    );
    let mut bytes = encode(&envelope(V07, messages()[1])).unwrap();
    let first_value = HEADER_LEN + 9 + 4;
    bytes[first_value..first_value + 4].copy_from_slice(&200_000_u32.to_le_bytes());
    assert_eq!(
        decode_message(&bytes),
        Err(DecodeError::InvalidField("setting.value"))
    );

    // Unknown kinds and outcomes are rejected; unknown IDs are not.
    let mut bytes = encode(&envelope(V07, messages()[2])).unwrap();
    bytes[HEADER_LEN + 9 + 2] = 9;
    assert_eq!(
        decode_message(&bytes),
        Err(DecodeError::InvalidField("setting.kind"))
    );
    let mut bytes = encode(&envelope(V07, messages()[3])).unwrap();
    bytes[HEADER_LEN + 13 + 2] = 9;
    assert_eq!(
        decode_message(&bytes),
        Err(DecodeError::InvalidField("setting.outcome"))
    );
    let future = [SettingEntry {
        id: SettingId::new(999).unwrap(),
        value: SettingValue::U32(1),
    }];
    let bytes = encode(&envelope(V07, update(WireList::new(&future)))).unwrap();
    assert!(decode_message(&bytes).is_ok());
}

#[test]
fn sources_validate_names_and_identity() {
    fn list<'a>(sources: &'a [Source<'a>]) -> Message<'a> {
        Message::SourceList(SourceList {
            sequence: Sequence::new(1),
            sources: WireList::new(sources),
        })
    }
    let long_name = "x".repeat(MAX_SOURCE_NAME_BYTES + 1);
    let bad = [
        Source {
            id: 0,
            ..SOURCES[0]
        },
        Source {
            width: 0,
            ..SOURCES[0]
        },
        Source {
            name: "",
            ..SOURCES[0]
        },
        Source {
            name: &long_name,
            ..SOURCES[0]
        },
    ];
    for source in bad {
        let one = [source];
        assert_eq!(
            encode(&envelope(V07, list(&one))),
            Err(EncodeError::InvalidField("source_list.source")),
            "{source:?}"
        );
    }
    let twice = [SOURCES[0], SOURCES[0]];
    assert_eq!(
        encode(&envelope(V07, list(&twice))),
        Err(EncodeError::InvalidField("source_list.id"))
    );

    let mut bytes = encode(&envelope(V07, messages()[4])).unwrap();
    let name = bytes.len() - 4;
    bytes[name] = 0xff;
    assert_eq!(decode_message(&bytes), Err(DecodeError::InvalidUtf8));
}

#[test]
fn largest_lists_fit_the_reliable_frame_limit() {
    let descriptors: Vec<SettingDescriptor> = (1..=MAX_SNAPSHOT_SETTINGS as u16)
        .map(|id| SettingDescriptor {
            id: SettingId::new(id).unwrap(),
            ..SNAPSHOT_SETTINGS[0]
        })
        .collect();
    let snapshot = |settings| {
        Message::SettingsSnapshot(SettingsSnapshot {
            sequence: Sequence::new(1),
            revision: 1,
            settings,
        })
    };
    let bytes = encode(&envelope(V07, snapshot(WireList::new(&descriptors)))).unwrap();
    assert_eq!(
        bytes.len(),
        HEADER_LEN + MAX_SETTINGS_SNAPSHOT_PAYLOAD_BYTES
    );
    let decoded = decode_message(&bytes).unwrap();
    let Message::SettingsSnapshot(decoded) = decoded.message else {
        panic!("expected a snapshot");
    };
    assert_eq!(decoded.settings.len(), MAX_SNAPSHOT_SETTINGS);
    assert!(decoded.settings.iter().eq(descriptors.iter().copied()));

    let too_many: Vec<SettingDescriptor> = (1..=MAX_SNAPSHOT_SETTINGS as u16 + 1)
        .map(|id| SettingDescriptor {
            id: SettingId::new(id).unwrap(),
            ..SNAPSHOT_SETTINGS[0]
        })
        .collect();
    assert_eq!(
        encode(&envelope(V07, snapshot(WireList::new(&too_many)))),
        Err(EncodeError::InvalidField("settings_snapshot.settings"))
    );

    let name = "ñ".repeat(MAX_SOURCE_NAME_BYTES / 2);
    let sources: Vec<Source<'_>> = (1..=MAX_SOURCES as u32)
        .map(|id| Source {
            id,
            kind: SourceKind::Window,
            name: &name,
            ..SOURCES[0]
        })
        .collect();
    let message = Message::SourceList(SourceList {
        sequence: Sequence::new(1),
        sources: WireList::new(&sources),
    });
    let bytes = encode(&envelope(V07, message)).unwrap();
    assert_eq!(bytes.len(), HEADER_LEN + MAX_SOURCE_LIST_PAYLOAD_BYTES);
    assert_eq!(bytes.len(), MAX_RELIABLE_MESSAGE_BYTES);
    assert_eq!(decode_message(&bytes), Ok(envelope(V07, message)));
}

#[test]
fn mutated_lists_never_panic_and_decoded_lists_keep_their_length() {
    let mut state = 0x2545_f491_u32;
    for message in messages() {
        let original = encode(&envelope(V07, message)).unwrap();
        for _ in 0..2_000 {
            let mut bytes = original.clone();
            for _ in 0..3 {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                let index = HEADER_LEN + (state as usize) % (bytes.len() - HEADER_LEN);
                bytes[index] = (state >> 8) as u8;
            }
            let Ok(decoded) = decode_message(&bytes) else {
                continue;
            };
            let lengths = match decoded.message {
                Message::SettingsSnapshot(m) => (m.settings.len(), m.settings.iter().count()),
                Message::SettingsUpdate(m) => (m.changes.len(), m.changes.iter().count()),
                Message::SettingsResult(m) => (m.results.len(), m.results.iter().count()),
                Message::SourceList(m) => (m.sources.len(), m.sources.iter().count()),
                _ => (0, 0),
            };
            assert_eq!(lengths.0, lengths.1);
            // Re-encoding a decoded message reproduces its bytes.
            assert_eq!(encode(&decoded).as_deref(), Ok(&bytes[..]));
        }
    }
}

/// v0.7 is still spoken (v0.8 only adds tags 29–30), and its messages keep
/// their v0.7 bytes inside a v0.8 session apart from the envelope minor.
#[test]
fn v07_messages_keep_their_bytes_in_newer_sessions() {
    const { assert!(PROTOCOL_MINOR > SETTINGS_DESKTOP_MINOR) };
    assert_eq!(SETTINGS_DESKTOP_MINOR, 7);
    for message in messages() {
        let old = encode(&envelope(V07, message)).unwrap();
        let current = envelope(v(PROTOCOL_MINOR), message);
        let mut new = encode(&current).unwrap();
        assert_eq!(&new[6..8], &PROTOCOL_MINOR.to_le_bytes());
        assert_eq!(decode_message(&new), Ok(current));
        new[6..8].copy_from_slice(&7_u16.to_le_bytes());
        assert_eq!(new, old, "{message:?}");
    }
}
