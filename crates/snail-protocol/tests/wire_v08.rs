//! v0.8 wire contract (RFC-0007): fixed byte vectors, version and capability
//! gating, and header/size validation for `MotionFieldChunk` and
//! `SswTelemetry`.

use snail_core::{FrameId, SessionId};
use snail_protocol::{
    decode_message, encode_message, message_permitted, motion_field_decoded_len, CapabilityFlags,
    DecodeError, EncodeError, Envelope, Message, MessageType, MotionFieldChunk,
    MotionFieldEncoding, MotionFieldFlags, ProtocolVersion, SettingApply, SettingDescriptor,
    SettingId, SettingValue, SettingsSnapshot, SswTelemetry, WireList, HEADER_LEN,
    LAN_DATAGRAM_BYTES, MAX_MOTION_CHUNKS, MAX_MOTION_FIELD_CHUNK_PAYLOAD_BYTES,
    MAX_MOTION_FIELD_DECODED, MOTION_CHUNK_BYTES, MOTION_FIELD_CHUNK_HEADER_LEN, PROTOCOL_MAJOR,
    PROTOCOL_MINOR, SSW_ESTIMATOR_RANGE, SSW_MINOR, SSW_MODE_RANGE, SSW_MOTION_BUDGET_DEFAULT_KBPS,
    SSW_MOTION_BUDGET_RANGE, SSW_TELEMETRY_LEN,
};

const SESSION: SessionId = SessionId::new(0x0011_2233_4455_6677_8899_aabb_ccdd_eeff);
const SESSION_BYTES: [u8; 16] = [
    0xff, 0xee, 0xdd, 0xcc, 0xbb, 0xaa, 0x99, 0x88, 0x77, 0x66, 0x55, 0x44, 0x33, 0x22, 0x11, 0x00,
];

const fn v(minor: u16) -> ProtocolVersion {
    ProtocolVersion::new(PROTOCOL_MAJOR, minor)
}

const V08: ProtocolVersion = v(8);

/// Five raw bytes: one block per eye, `(dx, dy)` pairs, one confidence byte.
const RAW_FIELD: [u8; 5] = [0x02, 0xfe, 0x00, 0x00, 0b0000_0011];

const fn head() -> MotionFieldFlags {
    MotionFieldFlags::HEAD_COMPENSATED
}

/// One-chunk raw field for a 1×1 grid per eye.
fn raw_chunk() -> MotionFieldChunk<'static> {
    MotionFieldChunk {
        frame_id: FrameId::new(1_000),
        prev_frame_id: FrameId::new(999),
        config_revision: 3,
        source_interval_ns: 13_888_889,
        eyes: 2,
        grid_w: 1,
        grid_h: 1,
        block_px: 16,
        quant: 2,
        flags: head(),
        encoding: MotionFieldEncoding::Raw,
        chunk_index: 0,
        chunk_count: 1,
        payload_total: 5,
        payload: &RAW_FIELD,
    }
}

/// Header of [`raw_chunk`], byte for byte as in RFC-0007 §2.1.
#[rustfmt::skip]
const RAW_CHUNK_HEADER: [u8; MOTION_FIELD_CHUNK_HEADER_LEN] = [
    0xe8, 0x03, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // frame_id 1000
    0xe7, 0x03, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // prev_frame_id 999
    0x03, 0x00, 0x00, 0x00, // config_revision 3
    0x79, 0xed, 0xd3, 0x00, // source_interval_ns 13 888 889 (72 Hz)
    0x02, // eyes
    0x01, 0x01, // grid 1x1
    0x10, // block_px 16
    0x02, // quant 2
    0x01, // flags HEAD_COMPENSATED
    0x00, // encoding raw
    0x00, 0x01, // chunk 0 of 1
    0x00, // reserved
    0x05, 0x00, // payload_total 5
];

/// Compressed field of `MOTION_CHUNK_BYTES + 100` bytes: two chunks.
fn compressed_chunk(index: u8, payload: &[u8]) -> MotionFieldChunk<'_> {
    MotionFieldChunk {
        source_interval_ns: 27_777_778,
        grid_w: 80,
        grid_h: 90,
        flags: head().union(MotionFieldFlags::SCENE_CUT),
        encoding: MotionFieldEncoding::DeltaZeroRun,
        chunk_index: index,
        chunk_count: 2,
        payload_total: u16::try_from(MOTION_CHUNK_BYTES + 100).unwrap(),
        payload,
        ..raw_chunk()
    }
}

const TELEMETRY: SswTelemetry = SswTelemetry {
    synth_frames: 1,
    real_frames: 2,
    skip_no_field: 3,
    skip_scene_cut: 4,
    skip_revision: 5,
    skip_ratio: 6,
    skip_prev_mismatch: 7,
    late_field: 8,
    chunks_rejected: 9,
    warp_gpu_us_p50: 4_321,
    warp_gpu_us_p95: u32::MAX,
    field_lead_us_p50: -1_500,
};

fn messages() -> [Message<'static>; 2] {
    [
        Message::MotionFieldChunk(raw_chunk()),
        Message::SswTelemetry(TELEMETRY),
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

fn assert_golden(original: Envelope<'_>, expected: &[u8]) {
    assert_eq!(encode(&original).as_deref(), Ok(expected), "{original:?}");
    assert_eq!(decode_message(expected), Ok(original));
}

/// Asserts that the encoder refuses `chunk` and that the decoder refuses the
/// same bytes, both naming `field`.
fn assert_rejected(chunk: MotionFieldChunk<'_>, field: &'static str) {
    assert_eq!(
        encode(&envelope(V08, Message::MotionFieldChunk(chunk))),
        Err(EncodeError::InvalidField(field)),
        "{chunk:?}"
    );
    let mut payload = header_bytes(&chunk).to_vec();
    payload.extend_from_slice(chunk.payload);
    assert_eq!(
        decode_message(&wire(8, 29, &payload)),
        Err(DecodeError::InvalidField(field)),
        "{chunk:?}"
    );
}

/// Serializes a chunk header without validating it, to feed the decoder.
fn header_bytes(chunk: &MotionFieldChunk<'_>) -> [u8; MOTION_FIELD_CHUNK_HEADER_LEN] {
    let mut bytes = [0_u8; MOTION_FIELD_CHUNK_HEADER_LEN];
    bytes[0..8].copy_from_slice(&chunk.frame_id.get().to_le_bytes());
    bytes[8..16].copy_from_slice(&chunk.prev_frame_id.get().to_le_bytes());
    bytes[16..20].copy_from_slice(&chunk.config_revision.to_le_bytes());
    bytes[20..24].copy_from_slice(&chunk.source_interval_ns.to_le_bytes());
    bytes[24] = chunk.eyes;
    bytes[25] = chunk.grid_w;
    bytes[26] = chunk.grid_h;
    bytes[27] = chunk.block_px;
    bytes[28] = chunk.quant;
    bytes[29] = chunk.flags.bits();
    bytes[30] = chunk.encoding as u8;
    bytes[31] = chunk.chunk_index;
    bytes[32] = chunk.chunk_count;
    bytes[34..36].copy_from_slice(&chunk.payload_total.to_le_bytes());
    bytes
}

#[test]
fn ssw_minor_is_v08_and_messages_keep_their_bytes_in_newer_sessions() {
    const { assert!(PROTOCOL_MINOR >= SSW_MINOR) };
    assert_eq!(SSW_MINOR, 8);
    assert_eq!(MessageType::MotionFieldChunk as u8, 29);
    assert_eq!(MessageType::SswTelemetry as u8, 30);
    assert_eq!(CapabilityFlags::SSW_V1.bits(), 1 << 9);
    for message in messages() {
        let old = encode(&envelope(V08, message)).unwrap();
        let current = envelope(v(PROTOCOL_MINOR), message);
        let mut new = encode(&current).unwrap();
        assert_eq!(&new[6..8], &PROTOCOL_MINOR.to_le_bytes());
        assert_eq!(decode_message(&new), Ok(current));
        new[6..8].copy_from_slice(&8_u16.to_le_bytes());
        assert_eq!(new, old, "{message:?}");
    }
}

#[test]
fn chunk_and_telemetry_sizes_match_the_rfc() {
    assert_eq!(MOTION_FIELD_CHUNK_HEADER_LEN, 36);
    assert_eq!(MOTION_CHUNK_BYTES, 1_352);
    assert_eq!(SSW_TELEMETRY_LEN, 48);
    assert_eq!(MAX_MOTION_FIELD_DECODED, 65_536);
    assert_eq!(
        HEADER_LEN + MAX_MOTION_FIELD_CHUNK_PAYLOAD_BYTES,
        LAN_DATAGRAM_BYTES
    );
    assert_eq!(usize::from(MAX_MOTION_CHUNKS) * MOTION_CHUNK_BYTES, 64_896);
    assert_eq!(header_bytes(&raw_chunk()), RAW_CHUNK_HEADER);
}

#[test]
fn every_v08_message_round_trips_and_rejects_truncation() {
    for message in messages() {
        let original = envelope(V08, message);
        let bytes = encode(&original).expect("sample message encodes");
        assert_eq!(decode_message(&bytes), Ok(original));
        for end in HEADER_LEN..bytes.len() {
            let mut truncated = bytes[..end].to_vec();
            let payload_len = u32::try_from(end - HEADER_LEN).unwrap();
            truncated[12..16].copy_from_slice(&payload_len.to_le_bytes());
            assert!(
                matches!(
                    decode_message(&truncated),
                    Err(DecodeError::Truncated { .. })
                ),
                "{message:?} cut at {end}"
            );
        }
        assert!(matches!(
            decode_message(&bytes[..bytes.len() - 1]),
            Err(DecodeError::Truncated { .. })
        ));
        // Extra bytes inside the declared payload are not part of a v0.8 body.
        let mut extended = bytes.clone();
        extended.push(0);
        let payload_len = u32::try_from(extended.len() - HEADER_LEN).unwrap();
        extended[12..16].copy_from_slice(&payload_len.to_le_bytes());
        assert_eq!(
            decode_message(&extended),
            Err(DecodeError::TrailingBytes(1))
        );
    }
}

#[test]
fn motion_field_chunk_has_stable_byte_vectors() {
    let mut payload = RAW_CHUNK_HEADER.to_vec();
    payload.extend_from_slice(&RAW_FIELD);
    assert_golden(
        envelope(V08, Message::MotionFieldChunk(raw_chunk())),
        &wire(8, 29, &payload),
    );

    // A two-chunk compressed field: chunk 0 is full, chunk 1 holds the rest.
    let first: Vec<u8> = (0..MOTION_CHUNK_BYTES).map(|i| i as u8).collect();
    let last = [0xa5_u8; 100];
    #[rustfmt::skip]
    let header = |index: u8| [
        0xe8, 0x03, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // frame_id 1000
        0xe7, 0x03, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // prev_frame_id 999
        0x03, 0x00, 0x00, 0x00, // config_revision 3
        0xf2, 0xda, 0xa7, 0x01, // source_interval_ns 27 777 778 (36 Hz)
        0x02, // eyes
        0x50, 0x5a, // grid 80x90
        0x10, // block_px 16
        0x02, // quant 2
        0x03, // HEAD_COMPENSATED | SCENE_CUT
        0x01, // delta + zero-run v1
        index, 0x02, // chunk `index` of 2
        0x00, // reserved
        0xac, 0x05, // payload_total 1452
    ];
    for (index, data) in [(0, &first[..]), (1, &last[..])] {
        let mut payload = header(index).to_vec();
        payload.extend_from_slice(data);
        let chunk = compressed_chunk(index, data);
        assert_eq!(chunk.payload_offset(), usize::from(index) * 1_352);
        assert_golden(
            envelope(V08, Message::MotionFieldChunk(chunk)),
            &wire(8, 29, &payload),
        );
    }
    assert!(compressed_chunk(0, &first).same_field_as(&compressed_chunk(1, &last)));
    assert_eq!(compressed_chunk(0, &first).decoded_len(), 32_400);
}

#[test]
fn ssw_telemetry_has_a_stable_byte_vector() {
    #[rustfmt::skip]
    let payload = [
        0x01, 0x00, 0x00, 0x00, // synth_frames
        0x02, 0x00, 0x00, 0x00, // real_frames
        0x03, 0x00, 0x00, 0x00, // skip_no_field
        0x04, 0x00, 0x00, 0x00, // skip_scene_cut
        0x05, 0x00, 0x00, 0x00, // skip_revision
        0x06, 0x00, 0x00, 0x00, // skip_ratio
        0x07, 0x00, 0x00, 0x00, // skip_prev_mismatch
        0x08, 0x00, 0x00, 0x00, // late_field
        0x09, 0x00, 0x00, 0x00, // chunks_rejected
        0xe1, 0x10, 0x00, 0x00, // warp_gpu_us_p50 4321
        0xff, 0xff, 0xff, 0xff, // warp_gpu_us_p95 saturated
        0x24, 0xfa, 0xff, 0xff, // field_lead_us_p50 -1500
    ];
    assert_eq!(payload.len(), SSW_TELEMETRY_LEN);
    assert_golden(
        envelope(V08, Message::SswTelemetry(TELEMETRY)),
        &wire(8, 30, &payload),
    );
}

#[test]
fn v08_messages_need_a_v08_session() {
    for message in messages() {
        for minor in [5, 6, 7] {
            assert_eq!(
                encode(&envelope(v(minor), message)),
                Err(EncodeError::UnsupportedVersion(v(minor))),
                "{message:?}"
            );
            let mut bytes = encode(&envelope(V08, message)).unwrap();
            bytes[6..8].copy_from_slice(&minor.to_le_bytes());
            assert_eq!(
                decode_message(&bytes),
                Err(DecodeError::UnsupportedMinor(minor)),
                "{message:?}"
            );
        }
    }
}

#[test]
fn permission_needs_the_minor_and_ssw_v1() {
    let ssw = CapabilityFlags::SSW_V1;
    let v07_features = CapabilityFlags::SETTINGS_V1
        .union(CapabilityFlags::DESKTOP_V1)
        .union(CapabilityFlags::POINTER_V1)
        .union(CapabilityFlags::PAIRING_V1);
    for message in messages() {
        assert!(message_permitted(V08, ssw, &message), "{message:?}");
        assert!(
            message_permitted(V08, ssw.union(v07_features), &message),
            "{message:?}"
        );
        assert!(!message_permitted(V08, v07_features, &message));
        assert!(!message_permitted(V08, CapabilityFlags::NONE, &message));
        for minor in [5, 6, 7] {
            assert!(!message_permitted(v(minor), ssw, &message), "{message:?}");
        }
    }
    // Intersection: a peer without the bit removes it from the session.
    let quest = ssw.union(CapabilityFlags::SETTINGS_V1);
    let old_pc = CapabilityFlags::SETTINGS_V1;
    assert!(!message_permitted(
        V08,
        quest.intersection(old_pc),
        &messages()[0]
    ));
    assert!(message_permitted(
        V08,
        quest.intersection(quest),
        &messages()[0]
    ));
}

#[test]
fn header_field_ranges_are_enforced() {
    let base = raw_chunk();
    for eyes in [0, 1, 3] {
        assert_rejected(MotionFieldChunk { eyes, ..base }, "motion_field.eyes");
    }
    for (grid_w, grid_h) in [(0, 1), (1, 0), (161, 1), (1, 161), (255, 255)] {
        assert_rejected(
            MotionFieldChunk {
                grid_w,
                grid_h,
                ..base
            },
            "motion_field.grid",
        );
    }
    for block_px in [0, 4, 12, 24, 64] {
        assert_rejected(
            MotionFieldChunk { block_px, ..base },
            "motion_field.block_px",
        );
    }
    for quant in [0, 3, 8] {
        assert_rejected(MotionFieldChunk { quant, ..base }, "motion_field.quant");
    }
    for flags in [
        MotionFieldFlags::NONE,
        MotionFieldFlags::SCENE_CUT,
        head().union(MotionFieldFlags::HAS_DISPARITY),
    ] {
        assert_rejected(MotionFieldChunk { flags, ..base }, "motion_field.flags");
    }
    for prev in [1_000, 1_001, u64::MAX] {
        assert_rejected(
            MotionFieldChunk {
                prev_frame_id: FrameId::new(prev),
                ..base
            },
            "motion_field.prev_frame_id",
        );
    }
    assert_rejected(
        MotionFieldChunk {
            config_revision: 0,
            ..base
        },
        "motion_field.config_revision",
    );
    for interval in [0, 999_999, 100_000_001, u32::MAX] {
        assert_rejected(
            MotionFieldChunk {
                source_interval_ns: interval,
                ..base
            },
            "motion_field.source_interval_ns",
        );
    }
    for interval in [1_000_000, 100_000_000] {
        let chunk = MotionFieldChunk {
            source_interval_ns: interval,
            ..base
        };
        let original = envelope(V08, Message::MotionFieldChunk(chunk));
        assert_eq!(decode_message(&encode(&original).unwrap()), Ok(original));
    }
}

#[test]
fn unknown_flag_bits_encodings_and_reserved_byte_are_rejected_by_the_decoder() {
    let mut payload = RAW_CHUNK_HEADER.to_vec();
    payload.extend_from_slice(&RAW_FIELD);
    for (offset, value, field) in [
        (29, 0x09, "motion_field.flags"),
        (29, 0x81, "motion_field.flags"),
        (30, 0x02, "motion_field.encoding"),
        (30, 0xff, "motion_field.encoding"),
        (33, 0x01, "motion_field.reserved"),
    ] {
        let mut bytes = payload.clone();
        bytes[offset] = value;
        assert_eq!(
            decode_message(&wire(8, 29, &bytes)),
            Err(DecodeError::InvalidField(field)),
            "byte {offset} = {value:#04x}"
        );
    }
    assert!(MotionFieldFlags::from_bits(0x08).is_none());
}

#[test]
fn decoded_size_is_bounded() {
    // 2 * 120 * 115 blocks decode to 62 100 bytes: accepted.
    let ok = MotionFieldChunk {
        grid_w: 120,
        grid_h: 115,
        ..compressed_chunk(1, &[0; 100])
    };
    assert_eq!(motion_field_decoded_len(2, 120, 115), 62_100);
    assert!(encode(&envelope(V08, Message::MotionFieldChunk(ok))).is_ok());
    // 2 * 160 * 160 blocks would decode to 115 200 bytes.
    for (grid_w, grid_h) in [(160, 160), (128, 115), (121, 121)] {
        assert!(motion_field_decoded_len(2, grid_w, grid_h) > MAX_MOTION_FIELD_DECODED);
        assert_rejected(
            MotionFieldChunk {
                grid_w,
                grid_h,
                ..ok
            },
            "motion_field.decoded_len",
        );
    }
}

#[test]
fn chunk_count_index_and_totals_are_consistent() {
    let base = raw_chunk();
    assert_rejected(
        MotionFieldChunk {
            payload_total: 0,
            payload: &[],
            ..base
        },
        "motion_field.payload_total",
    );
    // A raw field must carry exactly its decoded size.
    assert_rejected(
        MotionFieldChunk {
            payload_total: 4,
            payload: &RAW_FIELD[..4],
            ..base
        },
        "motion_field.payload_total",
    );
    let compressed = compressed_chunk(1, &[0; 100]);
    for chunk_count in [0, 1, 3, 49] {
        assert_rejected(
            MotionFieldChunk {
                chunk_count,
                ..compressed
            },
            "motion_field.chunk_count",
        );
    }
    for chunk_index in [2, 255] {
        assert_rejected(
            MotionFieldChunk {
                chunk_index,
                ..compressed
            },
            "motion_field.chunk_index",
        );
    }
    // More than 48 chunks of compressed data cannot be expressed.
    let too_big = MotionFieldChunk {
        payload_total: u16::try_from(48 * MOTION_CHUNK_BYTES + 1).unwrap(),
        chunk_count: 49,
        chunk_index: 0,
        ..compressed
    };
    assert_rejected(too_big, "motion_field.chunk_count");
    // Exactly 48 full chunks: the last one is full too.
    let full = vec![0_u8; MOTION_CHUNK_BYTES];
    let largest = MotionFieldChunk {
        payload_total: u16::try_from(48 * MOTION_CHUNK_BYTES).unwrap(),
        chunk_count: 48,
        chunk_index: 47,
        payload: &full,
        ..compressed
    };
    let bytes = encode(&envelope(V08, Message::MotionFieldChunk(largest))).unwrap();
    assert_eq!(bytes.len(), LAN_DATAGRAM_BYTES);
    assert_eq!(
        decode_message(&bytes),
        Ok(envelope(V08, Message::MotionFieldChunk(largest)))
    );
}

#[test]
fn chunk_payload_sizes_are_exact() {
    let full = vec![0_u8; MOTION_CHUNK_BYTES];
    let short = [0_u8; 100];
    // Encoder: a non-final chunk must be full and the final chunk the rest.
    for (index, payload) in [
        (0, &full[..MOTION_CHUNK_BYTES - 1]),
        (0, &short[..]),
        (1, &short[..99]),
        (1, &full[..]),
    ] {
        assert_eq!(
            encode(&envelope(
                V08,
                Message::MotionFieldChunk(compressed_chunk(index, payload))
            )),
            Err(EncodeError::InvalidField("motion_field.payload")),
            "chunk {index} with {} bytes",
            payload.len()
        );
    }
    // Decoder: the header fixes the length, so a short body is truncated and
    // a long one has trailing bytes.
    let mut payload = header_bytes(&compressed_chunk(0, &full)).to_vec();
    payload.extend_from_slice(&short);
    assert!(matches!(
        decode_message(&wire(8, 29, &payload)),
        Err(DecodeError::Truncated { .. })
    ));
    let mut payload = header_bytes(&compressed_chunk(1, &short)).to_vec();
    payload.extend_from_slice(&[0; 101]);
    assert_eq!(
        decode_message(&wire(8, 29, &payload)),
        Err(DecodeError::TrailingBytes(1))
    );
    // Above the per-message limit the envelope is refused before parsing.
    let mut payload = header_bytes(&compressed_chunk(0, &full)).to_vec();
    payload.extend_from_slice(&full);
    payload.push(0);
    assert_eq!(
        decode_message(&wire(8, 29, &payload)),
        Err(DecodeError::PayloadTooLarge {
            declared: MAX_MOTION_FIELD_CHUNK_PAYLOAD_BYTES + 1,
            maximum: MAX_MOTION_FIELD_CHUNK_PAYLOAD_BYTES,
        })
    );
}

#[test]
fn chunks_of_one_field_share_their_header() {
    let full = vec![0_u8; MOTION_CHUNK_BYTES];
    let first = compressed_chunk(0, &full);
    let last = compressed_chunk(1, &[0; 100]);
    assert!(first.same_field_as(&last));
    for other in [
        MotionFieldChunk {
            frame_id: FrameId::new(1_001),
            ..last
        },
        MotionFieldChunk {
            prev_frame_id: FrameId::new(998),
            ..last
        },
        MotionFieldChunk {
            config_revision: 4,
            ..last
        },
        MotionFieldChunk {
            source_interval_ns: 13_888_889,
            ..last
        },
        MotionFieldChunk { grid_w: 81, ..last },
        MotionFieldChunk {
            block_px: 32,
            ..last
        },
        MotionFieldChunk { quant: 4, ..last },
        MotionFieldChunk {
            flags: head(),
            ..last
        },
        MotionFieldChunk {
            encoding: MotionFieldEncoding::Raw,
            ..last
        },
        MotionFieldChunk {
            payload_total: 1_451,
            ..last
        },
    ] {
        assert!(!first.same_field_as(&other), "{other:?}");
    }
}

#[test]
fn mutated_chunks_never_panic_and_reencode_identically() {
    let mut state = 0x2545_f491_u32;
    let full = vec![0x5a_u8; MOTION_CHUNK_BYTES];
    let samples = [
        Message::MotionFieldChunk(raw_chunk()),
        Message::MotionFieldChunk(compressed_chunk(0, &full)),
        Message::SswTelemetry(TELEMETRY),
    ];
    for message in samples {
        let original = encode(&envelope(V08, message)).unwrap();
        for _ in 0..2_000 {
            let mut bytes = original.clone();
            for _ in 0..3 {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                let span = (bytes.len() - HEADER_LEN).min(MOTION_FIELD_CHUNK_HEADER_LEN + 8);
                let index = HEADER_LEN + (state as usize) % span;
                bytes[index] = (state >> 8) as u8;
            }
            let Ok(decoded) = decode_message(&bytes) else {
                continue;
            };
            assert_eq!(encode(&decoded).as_deref(), Ok(&bytes[..]));
        }
    }
}

#[test]
fn ssw_settings_travel_in_a_v07_snapshot() {
    let settings = [
        SettingDescriptor {
            id: SettingId::SSW_MODE,
            value: SettingValue::Enum(1),
            range: SSW_MODE_RANGE,
            apply: SettingApply::Live,
        },
        SettingDescriptor {
            id: SettingId::SSW_MOTION_BUDGET_KBPS,
            value: SettingValue::U32(SSW_MOTION_BUDGET_DEFAULT_KBPS),
            range: SSW_MOTION_BUDGET_RANGE,
            apply: SettingApply::Live,
        },
        SettingDescriptor {
            id: SettingId::SSW_ESTIMATOR,
            value: SettingValue::Enum(0),
            range: SSW_ESTIMATOR_RANGE,
            apply: SettingApply::Live,
        },
    ];
    assert_eq!(
        [
            SettingId::SSW_MODE.get(),
            SettingId::SSW_MOTION_BUDGET_KBPS.get(),
            SettingId::SSW_ESTIMATOR.get()
        ],
        [15, 16, 17]
    );
    let snapshot = Message::SettingsSnapshot(SettingsSnapshot {
        sequence: snail_protocol::Sequence::new(1),
        revision: 2,
        settings: WireList::new(&settings),
    });
    let bytes = encode(&envelope(V08, snapshot)).unwrap();
    #[rustfmt::skip]
    let budget = [
        0x10, 0x00, 0x01, 0x00, // id 16, U32, Live
        0xd0, 0x07, 0x00, 0x00, // 2000 kbps
        0xfa, 0x00, 0x00, 0x00, // minimum 250
        0x40, 0x1f, 0x00, 0x00, // maximum 8000
        0xfa, 0x00, 0x00, 0x00, // step 250
    ];
    let second = HEADER_LEN + 9 + 20;
    assert_eq!(&bytes[second..second + 20], &budget);
    assert_eq!(decode_message(&bytes), Ok(envelope(V08, snapshot)));
}
