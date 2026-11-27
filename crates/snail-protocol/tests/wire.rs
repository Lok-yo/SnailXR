use snail_core::{
    Capabilities, ClockDomain, ControllerId, FrameId, Pose, SessionId, StreamConfiguration,
    TimestampNs,
};
use snail_protocol::{
    decode_frame_metadata, decode_message, decode_message_prefix, encode_frame_metadata,
    encode_message, CapabilityFlags, ClientHello, ClientTelemetry, ClockSyncComplete, CodecId,
    CodecSet, ControllerState, DecodeError, Disconnect, DisconnectReason, EncodeError,
    EndpointCapabilities, Envelope, FrameFlags, FrameMetadata, HapticFeedback, Heartbeat,
    KeyframeReason, KeyframeRequest, Message, PoseFlags, ProtocolVersion, Sequence, ServerHello,
    StreamId, StreamProtocolConfiguration, StreamReady, StreamStart, StreamStop, StreamStopReason,
    TelemetryQuantiles, TrackedPose, TrackingPacket, VideoFeedback, VideoPacket, VideoShardPacket,
    ViewLayout, FRAME_METADATA_LEN, HEADER_LEN, LAN_DATAGRAM_BYTES, MAX_AUDIO_PACKET_PAYLOAD_BYTES,
    MAX_CLIENT_NAME_BYTES, MAX_CONTROL_PAYLOAD_BYTES, MAX_MOTION_FIELD_CHUNK_PAYLOAD_BYTES,
    MAX_SETTINGS_SNAPSHOT_PAYLOAD_BYTES, MAX_SOURCE_LIST_PAYLOAD_BYTES, MAX_TRACKING_PAYLOAD_BYTES,
    MAX_VIDEO_DATA_BYTES, MAX_VIDEO_PAYLOAD_BYTES, MAX_VIDEO_SHARD_BYTES,
    MAX_VIDEO_SHARD_PAYLOAD_BYTES, PROTOCOL_MAGIC, PROTOCOL_MAJOR, PROTOCOL_MINOR,
};
use snail_protocol::{ClockSyncRequest, ClockSyncResponse};

const SESSION: SessionId = SessionId::new(0x0011_2233_4455_6677_8899_aabb_ccdd_eeff);
const VERSION: ProtocolVersion = ProtocolVersion::new(PROTOCOL_MAJOR, PROTOCOL_MINOR);
const VIDEO_BYTES: &[u8] = &[0xde, 0xad, 0xbe, 0xef];

fn codec() -> CodecId {
    CodecId::new(1).expect("codec ID one is defined")
}

fn stream_id() -> StreamId {
    StreamId::new(9).expect("nonzero stream ID is valid")
}

fn capabilities() -> EndpointCapabilities {
    EndpointCapabilities {
        limits: Capabilities::new(4_096, 2_160, 120_000, 100_000_000)
            .expect("nonzero capability limits are valid"),
        codecs: CodecSet::EMPTY.with(codec()),
        features: CapabilityFlags::HEAD_POSE.union(CapabilityFlags::PRIMARY_CONTROLLER_POSE),
    }
}

fn stream_configuration() -> StreamProtocolConfiguration {
    StreamProtocolConfiguration {
        stream: StreamConfiguration::new(3_840, 2_160, 90_000, 80_000_000)
            .expect("nonzero stream configuration is valid"),
        codec: codec(),
        view_layout: ViewLayout::StereoSideBySide,
    }
}

fn tracked_pose() -> TrackedPose {
    TrackedPose {
        pose: Pose::IDENTITY,
        flags: PoseFlags::POSITION_VALID
            .union(PoseFlags::ORIENTATION_VALID)
            .union(PoseFlags::TRACKED)
            .union(PoseFlags::POSITION_TRACKED)
            .union(PoseFlags::ORIENTATION_TRACKED),
    }
}

fn controller(id: ControllerId) -> ControllerState {
    ControllerState {
        controller_id: id,
        tracked_pose: tracked_pose(),
        buttons: 0b101,
        trigger: 0.25,
        grip: 0.5,
        thumbstick: [-0.75, 1.0],
    }
}

fn tracking_packet(controller_count: usize) -> TrackingPacket {
    let controllers = match controller_count {
        0 => [None, None],
        1 => [Some(controller(ControllerId::LEFT)), None],
        2 => [
            Some(controller(ControllerId::LEFT)),
            Some(controller(ControllerId::RIGHT)),
        ],
        _ => panic!("tracking fixtures support at most two controllers"),
    };
    TrackingPacket {
        sequence: Sequence::new(5),
        observed_time: TimestampNs::new(ClockDomain::Headset, 3_000),
        pose_time: TimestampNs::new(ClockDomain::Headset, 3_100),
        target_display_time: TimestampNs::new(ClockDomain::Headset, 4_000),
        reference_space_generation: Some(2),
        head: tracked_pose(),
        controllers,
    }
}

fn legacy_tracking_packet() -> TrackingPacket {
    let flags = PoseFlags::POSITION_VALID
        .union(PoseFlags::ORIENTATION_VALID)
        .union(PoseFlags::TRACKED);
    TrackingPacket {
        reference_space_generation: None,
        head: TrackedPose {
            pose: Pose::IDENTITY,
            flags,
        },
        controllers: [None, None],
        ..tracking_packet(0)
    }
}

fn frame_metadata() -> FrameMetadata {
    FrameMetadata {
        frame_id: FrameId::new(44),
        config_revision: 3,
        source_time: TimestampNs::new(ClockDomain::Pc, 10_000),
        target_display_time: TimestampNs::new(ClockDomain::Headset, 20_000),
        render_pose_time: TimestampNs::new(ClockDomain::Headset, 19_000),
        render_pose: Pose::IDENTITY,
        reference_space_generation: 2,
        flags: FrameFlags::KEYFRAME.union(FrameFlags::REFERENCE_FRAME),
    }
}

fn messages() -> [Message<'static>; 17] {
    [
        Message::ClientHello(ClientHello {
            sequence: Sequence::new(1),
            version: VERSION,
            client_name: "test-headset",
            capabilities: capabilities(),
        }),
        Message::ServerHello(ServerHello {
            sequence: Sequence::new(2),
            accepted_version: VERSION,
            session_id: SESSION,
            capabilities: capabilities(),
        }),
        Message::Heartbeat(Heartbeat {
            sequence: Sequence::new(3),
            local_time: TimestampNs::new(ClockDomain::Pc, 1_000),
        }),
        Message::ClockSyncRequest(ClockSyncRequest {
            sequence: Sequence::new(4),
            t1: TimestampNs::new(ClockDomain::Headset, 2_000),
        }),
        Message::ClockSyncResponse(ClockSyncResponse {
            sequence: Sequence::new(4),
            t1: TimestampNs::new(ClockDomain::Headset, 2_000),
            t2: TimestampNs::new(ClockDomain::Pc, 2_100),
            t3: TimestampNs::new(ClockDomain::Pc, 2_110),
        }),
        Message::ClockSyncComplete(ClockSyncComplete {
            sequence: Sequence::new(4),
            t1: TimestampNs::new(ClockDomain::Headset, 2_000),
            t2: TimestampNs::new(ClockDomain::Pc, 2_100),
            t3: TimestampNs::new(ClockDomain::Pc, 2_110),
            t4: TimestampNs::new(ClockDomain::Headset, 2_020),
        }),
        Message::Tracking(tracking_packet(2)),
        Message::Disconnect(Disconnect {
            sequence: Sequence::new(6),
            reason: DisconnectReason::Requested,
        }),
        Message::StreamStart(StreamStart {
            sequence: Sequence::new(7),
            stream_id: stream_id(),
            config_revision: 3,
            initial_frame_id: FrameId::new(40),
            configuration: stream_configuration(),
            content: snail_protocol::StreamContent::Immersive,
        }),
        Message::StreamReady(StreamReady {
            sequence: Sequence::new(8),
            stream_id: stream_id(),
            config_revision: 3,
        }),
        Message::Video(VideoPacket {
            sequence: Sequence::new(9),
            stream_id: stream_id(),
            metadata: frame_metadata(),
            packet_index: 1,
            packet_count: 3,
            fragment_offset: 4,
            encoded_frame_len: 12,
            payload: VIDEO_BYTES,
        }),
        Message::KeyframeRequest(KeyframeRequest {
            sequence: Sequence::new(10),
            stream_id: stream_id(),
            reason: KeyframeReason::FrameLoss,
            last_good_frame: FrameId::new(43),
        }),
        Message::StreamStop(StreamStop {
            sequence: Sequence::new(11),
            stream_id: stream_id(),
            reason: StreamStopReason::Reconfigure,
        }),
        Message::VideoFeedback(VideoFeedback {
            sequence: Sequence::new(12),
            stream_id: stream_id(),
            observed_time: TimestampNs::new(ClockDomain::Headset, 21_000),
            expected_packets: 100,
            received_packets: 99,
            packet_shortfall: 1,
            duplicate_packets: 0,
            reordered_packets: 2,
            completed_frames: 8,
            dropped_frames: 1,
            maximum_sequence_gap: 1,
        }),
        Message::HapticFeedback(HapticFeedback {
            sequence: Sequence::new(13),
            controller_id: ControllerId::RIGHT,
            duration_ns: 15_000_000,
            frequency_hz: 160.0,
            amplitude: 0.75,
        }),
        Message::ClientTelemetry(ClientTelemetry {
            sequence: Sequence::new(14),
            stream_id: stream_id(),
            observed_time: TimestampNs::new(ClockDomain::Headset, 22_000),
            rtt_ns: 2_500_000,
            clock_uncertainty_ns: 350_000,
            presentation_late_drops: 1,
            reassembly: TelemetryQuantiles {
                total_observations: 10,
                retained_observations: 10,
                minimum_ns: 100_000,
                p50_ns: 200_000,
                p95_ns: 400_000,
                maximum_ns: 500_000,
            },
            decode: TelemetryQuantiles::default(),
            ahb_convert: TelemetryQuantiles::default(),
            pose_age_at_present: TelemetryQuantiles::default(),
            source_mapped_to_present: TelemetryQuantiles::default(),
            lan_source_to_receive: TelemetryQuantiles::default(),
        }),
        Message::VideoShard(VideoShardPacket {
            sequence: Sequence::new(15),
            stream_id: stream_id(),
            frame_id: FrameId::new(44),
            config_revision: 3,
            target_display_time: TimestampNs::new(ClockDomain::Headset, 20_000),
            flags: FrameFlags::KEYFRAME.union(FrameFlags::REFERENCE_FRAME),
            payload_total_len: FRAME_METADATA_LEN as u32 + 4,
            shard_bytes: 101,
            data_shards: 1,
            parity_shards: 1,
            group_size: 1,
            shard_index: 0,
            payload: &[0x42; 101],
        }),
    ]
}

fn envelope(message: Message<'static>) -> Envelope<'static> {
    Envelope {
        version: VERSION,
        session_id: if matches!(message, Message::ClientHello(_)) {
            SessionId::new(0)
        } else {
            SESSION
        },
        message,
    }
}

#[test]
fn every_current_message_has_a_serialization_round_trip() {
    let mut buffer = [0_u8; 2_048];

    for message in messages() {
        let original = envelope(message);
        let written = encode_message(&original, &mut buffer).expect("sample message must encode");
        let decoded = decode_message(&buffer[..written]).expect("encoded message must decode");
        assert_eq!(decoded, original);
    }
}

#[test]
fn every_current_message_rejects_truncated_input() {
    let mut buffer = [0_u8; 2_048];

    for message in messages() {
        let original = envelope(message);
        let written = encode_message(&original, &mut buffer).expect("sample message must encode");
        assert!(matches!(
            decode_message(&buffer[..written - 1]),
            Err(DecodeError::Truncated { .. })
        ));
    }
}

#[test]
fn heartbeat_has_a_stable_golden_wire_vector() {
    let original = Envelope {
        version: ProtocolVersion::new(PROTOCOL_MAJOR, 4),
        session_id: SessionId::new(1),
        message: Message::Heartbeat(Heartbeat {
            sequence: Sequence::new(0x0102_0304),
            local_time: TimestampNs::new(ClockDomain::Pc, 0x0102_0304_0506_0708),
        }),
    };
    let expected = [
        0x53, 0x4e, 0x58, 0x52, // literal SNXR
        0x00, 0x00, 0x04, 0x00, // version 0.4
        0x03, 0x00, 0x00, 0x00, // Heartbeat, flags, reserved
        0x0d, 0x00, 0x00, 0x00, // 13-byte payload
        0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // session low
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // session high
        0x04, 0x03, 0x02, 0x01, // sequence
        0x00, // PC clock domain
        0x08, 0x07, 0x06, 0x05, 0x04, 0x03, 0x02, 0x01, // timestamp
    ];
    let mut encoded = [0_u8; 64];
    let written = encode_message(&original, &mut encoded).expect("golden message must encode");

    assert_eq!(&encoded[..written], &expected);
    assert_eq!(decode_message(&expected), Ok(original));
}

#[test]
fn video_feedback_has_a_stable_golden_wire_vector() {
    let original = Envelope {
        version: ProtocolVersion::new(PROTOCOL_MAJOR, 4),
        ..envelope(messages()[13])
    };
    let expected = [
        0x53, 0x4e, 0x58, 0x52, // literal SNXR
        0x00, 0x00, 0x04, 0x00, // version 0.4
        0x0e, 0x00, 0x00, 0x00, // VideoFeedback, flags, reserved
        0x45, 0x00, 0x00, 0x00, // 69-byte payload
        0xff, 0xee, 0xdd, 0xcc, 0xbb, 0xaa, 0x99, 0x88, // session low
        0x77, 0x66, 0x55, 0x44, 0x33, 0x22, 0x11, 0x00, // session high
        0x0c, 0x00, 0x00, 0x00, // feedback sequence
        0x09, 0x00, 0x00, 0x00, // stream ID
        0x01, // headset clock domain
        0x08, 0x52, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // observed time
        0x64, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // expected packets
        0x63, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // received packets
        0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // shortfall
        0x00, 0x00, 0x00, 0x00, // duplicates
        0x02, 0x00, 0x00, 0x00, // reordered
        0x08, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // complete frames
        0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // dropped frames
        0x01, 0x00, 0x00, 0x00, // maximum sequence gap
    ];
    let mut encoded = [0_u8; 128];
    let written = encode_message(&original, &mut encoded).expect("feedback must encode");

    assert_eq!(&encoded[..written], &expected);
    assert_eq!(decode_message(&expected), Ok(original));
}

fn decode_hex_vector(hex: &str) -> Vec<u8> {
    assert!(hex.len().is_multiple_of(2));
    hex.as_bytes()
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| {
            let pair = core::str::from_utf8(pair).expect("golden hex is ASCII");
            u8::from_str_radix(pair, 16).expect("golden vector contains only hexadecimal digits")
        })
        .collect()
}

#[test]
fn tracking_v04_has_stable_zero_one_and_two_controller_vectors() {
    let vectors = [
        (
            0,
            "534e585200000400060100005a000000ffeeddccbbaa9988776655443322110005\
             00000001b80b000000000000011c0c00000000000001a00f0000000000000000\
             000000000000000000000000000000000000000000000000803f000000000000\
             000000000000000000000000000000000000d3000002000000",
            HEADER_LEN + 90,
        ),
        (
            1,
            "534e58520000040006010000a6000000ffeeddccbbaa99887766554433221100\
             0500000001b80b000000000000011c0c00000000000001a00f00000000000000\
             00000000000000000000000000000000000000000000000000803f0000000000\
             00000000000000000000000000000000000000d3000100000000000000000000\
             000000000000000000000000000000000000803f000000000000000000000000\
             000000000000000000000000d300050000000000803e0000003f000040bf0000\
             803f02000000",
            HEADER_LEN + 166,
        ),
        (
            2,
            "534e58520000040006010000f2000000ffeeddccbbaa99887766554433221100\
             0500000001b80b000000000000011c0c00000000000001a00f00000000000000\
             00000000000000000000000000000000000000000000000000803f0000000000\
             00000000000000000000000000000000000000d3000300000000000000000000\
             000000000000000000000000000000000000803f000000000000000000000000\
             000000000000000000000000d300050000000000803e0000003f000040bf0000\
             803f01000000000000000000000000000000000000000000000000000000803f\
             000000000000000000000000000000000000000000000000d300050000000000\
             803e0000003f000040bf0000803f02000000",
            HEADER_LEN + 242,
        ),
    ];

    for (controller_count, hex, expected_len) in vectors {
        let expected = decode_hex_vector(&hex.replace(char::is_whitespace, ""));
        let original = Envelope {
            version: ProtocolVersion::new(PROTOCOL_MAJOR, 4),
            ..envelope(Message::Tracking(tracking_packet(controller_count)))
        };
        let mut encoded = [0_u8; 512];
        let written = encode_message(&original, &mut encoded).expect("tracking must encode");

        assert_eq!(written, expected_len);
        assert_eq!(expected.len(), expected_len);
        assert_eq!(&encoded[..written], expected);
        assert_eq!(decode_message(&expected), Ok(original));
    }
}

#[test]
fn tracking_v04_suffix_and_legacy_versions_are_explicit() {
    let mut bytes = [0_u8; 512];

    for minor in 1..=3 {
        let version = ProtocolVersion::new(PROTOCOL_MAJOR, minor);
        let legacy = Envelope {
            version,
            session_id: SESSION,
            message: Message::Tracking(legacy_tracking_packet()),
        };
        let written = encode_message(&legacy, &mut bytes).expect("legacy tracking must encode");
        assert_eq!(written, HEADER_LEN + 86);
        assert_eq!(bytes[9], 0);
        assert_eq!(decode_message(&bytes[..written]), Ok(legacy));
    }

    let v4 = envelope(Message::Tracking(tracking_packet(0)));
    let written = encode_message(&v4, &mut bytes).expect("v0.4 tracking must encode");
    assert_eq!(written, HEADER_LEN + 90);
    assert_eq!(bytes[9], 1, "the mandatory appended field must be flagged");

    let mut missing_requirement = bytes[..written].to_vec();
    missing_requirement[9] = 0;
    assert_eq!(
        decode_message(&missing_requirement),
        Err(DecodeError::InvalidHeaderFlags(0))
    );

    let mut future_mandatory = bytes[..written].to_vec();
    future_mandatory[6..8].copy_from_slice(&(PROTOCOL_MINOR + 1).to_le_bytes());
    assert_eq!(
        decode_message(&future_mandatory),
        Err(DecodeError::UnsupportedMinor(PROTOCOL_MINOR + 1))
    );

    let mut future_optional = bytes[..written].to_vec();
    future_optional[6..8].copy_from_slice(&(PROTOCOL_MINOR + 1).to_le_bytes());
    future_optional[9] = 0;
    future_optional[12..16].copy_from_slice(&91_u32.to_le_bytes());
    future_optional.push(0xaa);
    let decoded = decode_message(&future_optional).expect("optional future suffix is skippable");
    assert_eq!(decoded.version.minor, PROTOCOL_MINOR + 1);
    assert!(matches!(
        decoded.message,
        Message::Tracking(TrackingPacket {
            reference_space_generation: Some(2),
            ..
        })
    ));

    let v4_without_generation = Envelope {
        message: Message::Tracking(TrackingPacket {
            reference_space_generation: None,
            ..tracking_packet(0)
        }),
        ..v4
    };
    assert_eq!(
        encode_message(&v4_without_generation, &mut bytes),
        Err(EncodeError::InvalidField(
            "tracking.reference_space_generation"
        ))
    );

    let v3_with_generation = Envelope {
        version: ProtocolVersion::new(PROTOCOL_MAJOR, 3),
        message: Message::Tracking(tracking_packet(0)),
        ..v4
    };
    assert_eq!(
        encode_message(&v3_with_generation, &mut bytes),
        Err(EncodeError::InvalidField(
            "tracking.reference_space_generation"
        ))
    );

    let v3_with_v4_flags = Envelope {
        version: ProtocolVersion::new(PROTOCOL_MAJOR, 3),
        message: Message::Tracking(TrackingPacket {
            reference_space_generation: None,
            ..tracking_packet(0)
        }),
        ..v4
    };
    assert_eq!(
        encode_message(&v3_with_v4_flags, &mut bytes),
        Err(EncodeError::InvalidField("tracking.head"))
    );
}

#[test]
fn tracking_v04_rejects_invalid_generation_flags_and_pose_data() {
    let original = envelope(Message::Tracking(tracking_packet(0)));
    let mut bytes = [0_u8; 512];
    let written = encode_message(&original, &mut bytes).expect("tracking must encode");

    let mut invalid = bytes[..written].to_vec();
    invalid[written - 4..written].fill(0);
    assert_eq!(
        decode_message(&invalid),
        Err(DecodeError::InvalidField(
            "tracking.reference_space_generation"
        ))
    );

    let head_offset = HEADER_LEN + 4 + 3 * 9;
    let head_flags_offset = head_offset + 52;
    let mut invalid = bytes[..written].to_vec();
    invalid[head_flags_offset..head_flags_offset + 2]
        .copy_from_slice(&(tracked_pose().flags.bits() | (1 << 8)).to_le_bytes());
    assert_eq!(
        decode_message(&invalid),
        Err(DecodeError::InvalidField("pose.flags"))
    );

    let mut invalid = bytes[..written].to_vec();
    invalid[head_offset..head_offset + 4].copy_from_slice(&f32::NAN.to_le_bytes());
    assert_eq!(
        decode_message(&invalid),
        Err(DecodeError::InvalidField("pose"))
    );

    let mut invalid = bytes[..written].to_vec();
    let orientation_w_offset = head_offset + 3 * 4 + 3 * 4;
    invalid[orientation_w_offset..orientation_w_offset + 4].fill(0);
    assert_eq!(
        decode_message(&invalid),
        Err(DecodeError::InvalidField("pose.orientation"))
    );

    let mut invalid = bytes[..written].to_vec();
    invalid[HEADER_LEN + 4] = ClockDomain::Pc as u8;
    assert_eq!(
        decode_message(&invalid),
        Err(DecodeError::InvalidField("tracking.observed_time"))
    );
}

#[test]
fn tracking_v04_validates_independent_tracking_provenance() {
    let position_only = PoseFlags::POSITION_VALID.union(PoseFlags::POSITION_TRACKED);
    let valid = TrackingPacket {
        head: TrackedPose {
            pose: Pose::IDENTITY,
            flags: position_only,
        },
        ..tracking_packet(0)
    };
    encode_message(&envelope(Message::Tracking(valid)), &mut [0_u8; 512])
        .expect("independent position tracking is valid");

    let tracked_but_invalid = TrackingPacket {
        head: TrackedPose {
            pose: Pose::IDENTITY,
            flags: PoseFlags::POSITION_TRACKED,
        },
        ..tracking_packet(0)
    };
    assert_eq!(
        encode_message(
            &envelope(Message::Tracking(tracked_but_invalid)),
            &mut [0_u8; 512],
        ),
        Err(EncodeError::InvalidField("tracking.head"))
    );

    let missing_summary = TrackingPacket {
        head: TrackedPose {
            pose: Pose::IDENTITY,
            flags: PoseFlags::POSITION_VALID
                .union(PoseFlags::ORIENTATION_VALID)
                .union(PoseFlags::POSITION_TRACKED)
                .union(PoseFlags::ORIENTATION_TRACKED),
        },
        ..tracking_packet(0)
    };
    assert_eq!(
        encode_message(
            &envelope(Message::Tracking(missing_summary)),
            &mut [0_u8; 512],
        ),
        Err(EncodeError::InvalidField("tracking.head"))
    );
}

#[test]
fn tracking_v04_rejects_truncation_at_every_byte() {
    let original = envelope(Message::Tracking(tracking_packet(2)));
    let mut bytes = [0_u8; 512];
    let written = encode_message(&original, &mut bytes).expect("tracking must encode");

    for truncated_len in 0..written {
        assert!(
            matches!(
                decode_message(&bytes[..truncated_len]),
                Err(DecodeError::Truncated { .. })
            ),
            "length {truncated_len} must be rejected as truncated"
        );
    }
}

#[test]
fn prefix_decoder_supports_coalesced_reliable_stream_frames() {
    let first = envelope(messages()[2]);
    let second = envelope(messages()[7]);
    let mut first_bytes = [0_u8; 128];
    let mut second_bytes = [0_u8; 128];
    let first_len = encode_message(&first, &mut first_bytes).expect("heartbeat must encode");
    let second_len = encode_message(&second, &mut second_bytes).expect("disconnect must encode");
    let mut coalesced = Vec::new();
    coalesced.extend_from_slice(&first_bytes[..first_len]);
    coalesced.extend_from_slice(&second_bytes[..second_len]);

    let (decoded, consumed) =
        decode_message_prefix(&coalesced).expect("first complete frame must decode");
    assert_eq!(decoded, first);
    assert_eq!(consumed, first_len);
    assert_eq!(
        decode_message(&coalesced),
        Err(DecodeError::TrailingBytes(second_len))
    );
}

#[test]
fn newer_minor_accepts_optional_suffix_but_rejects_mandatory_requirement() {
    let original = envelope(messages()[2]);
    let mut bytes = vec![0_u8; 128];
    let written = encode_message(&original, &mut bytes).expect("heartbeat must encode");
    bytes.truncate(written);
    bytes[6..8].copy_from_slice(&(PROTOCOL_MINOR + 1).to_le_bytes());
    let extended_payload_len = 15_u32;
    bytes[12..16].copy_from_slice(&extended_payload_len.to_le_bytes());
    bytes.extend_from_slice(&[0xaa, 0xbb]);

    let decoded = decode_message(&bytes).expect("optional future suffix must be skippable");
    assert_eq!(decoded.version.minor, PROTOCOL_MINOR + 1);
    assert!(matches!(decoded.message, Message::Heartbeat(_)));

    bytes[9] = 1;
    assert_eq!(
        decode_message(&bytes),
        Err(DecodeError::UnsupportedMinor(PROTOCOL_MINOR + 1))
    );
}

#[test]
fn older_messages_remain_decodable_but_new_messages_require_their_minor() {
    let version_one = ProtocolVersion::new(PROTOCOL_MAJOR, 1);
    let heartbeat = Envelope {
        version: version_one,
        session_id: SESSION,
        message: messages()[2],
    };
    let mut bytes = [0_u8; 128];
    let written = encode_message(&heartbeat, &mut bytes).expect("v0.1 heartbeat must still encode");
    assert_eq!(decode_message(&bytes[..written]), Ok(heartbeat));

    let complete = Envelope {
        version: version_one,
        session_id: SESSION,
        message: messages()[5],
    };
    assert_eq!(
        encode_message(&complete, &mut bytes),
        Err(EncodeError::UnsupportedVersion(version_one))
    );

    let version_two = ProtocolVersion::new(PROTOCOL_MAJOR, 2);
    let feedback = Envelope {
        version: version_two,
        session_id: SESSION,
        message: messages()[13],
    };
    assert_eq!(
        encode_message(&feedback, &mut bytes),
        Err(EncodeError::UnsupportedVersion(version_two))
    );
}

#[test]
fn video_feedback_validates_domain_and_shortfall_bound() {
    let feedback = match messages()[13] {
        Message::VideoFeedback(value) => value,
        _ => unreachable!("sample index is video feedback"),
    };
    assert_eq!(feedback.packet_shortfall_ppm(), 10_000);

    let invalid_domain = VideoFeedback {
        observed_time: TimestampNs::new(ClockDomain::Pc, 21_000),
        ..feedback
    };
    assert_eq!(
        encode_message(
            &Envelope {
                version: VERSION,
                session_id: SESSION,
                message: Message::VideoFeedback(invalid_domain),
            },
            &mut [0_u8; 128],
        ),
        Err(EncodeError::InvalidField("video_feedback.observed_time"))
    );

    let invalid_shortfall = VideoFeedback {
        packet_shortfall: feedback.expected_packets + 1,
        ..feedback
    };
    assert_eq!(
        encode_message(
            &Envelope {
                version: VERSION,
                session_id: SESSION,
                message: Message::VideoFeedback(invalid_shortfall),
            },
            &mut [0_u8; 128],
        ),
        Err(EncodeError::InvalidField("video_feedback.packet_shortfall"))
    );
}

#[test]
fn malformed_headers_and_lengths_are_rejected_before_body_parsing() {
    let original = envelope(messages()[2]);
    let mut bytes = [0_u8; 128];
    let written = encode_message(&original, &mut bytes).expect("heartbeat must encode");

    let mut invalid = bytes[..written].to_vec();
    invalid[0] = b'X';
    assert_eq!(decode_message(&invalid), Err(DecodeError::InvalidMagic));

    let mut invalid = bytes[..written].to_vec();
    invalid[4..6].copy_from_slice(&1_u16.to_le_bytes());
    assert_eq!(
        decode_message(&invalid),
        Err(DecodeError::UnsupportedMajor(1))
    );

    let mut invalid = bytes[..written].to_vec();
    invalid[12..16].copy_from_slice(&((MAX_CONTROL_PAYLOAD_BYTES + 1) as u32).to_le_bytes());
    assert_eq!(
        decode_message(&invalid),
        Err(DecodeError::PayloadTooLarge {
            declared: MAX_CONTROL_PAYLOAD_BYTES + 1,
            maximum: MAX_CONTROL_PAYLOAD_BYTES,
        })
    );
}

#[test]
fn session_and_buffer_limits_are_enforced_on_encode() {
    let heartbeat = messages()[2];
    let invalid_session = Envelope {
        version: VERSION,
        session_id: SessionId::new(0),
        message: heartbeat,
    };
    assert_eq!(
        encode_message(&invalid_session, &mut [0_u8; 128]),
        Err(EncodeError::InvalidSession)
    );

    let valid = envelope(heartbeat);
    assert!(matches!(
        encode_message(&valid, &mut [0_u8; HEADER_LEN]),
        Err(EncodeError::BufferTooSmall { .. })
    ));

    let oversized_name = "x".repeat(MAX_CLIENT_NAME_BYTES + 1);
    let hello = Envelope {
        version: VERSION,
        session_id: SessionId::new(0),
        message: Message::ClientHello(ClientHello {
            sequence: Sequence::new(1),
            version: VERSION,
            client_name: &oversized_name,
            capabilities: capabilities(),
        }),
    };
    assert_eq!(
        encode_message(&hello, &mut [0_u8; 256]),
        Err(EncodeError::InvalidField("client_hello.client_name"))
    );
}

#[test]
fn v04_tracking_only_handshake_does_not_claim_a_codec() {
    let tracking_only = EndpointCapabilities {
        limits: capabilities().limits,
        codecs: CodecSet::EMPTY,
        features: CapabilityFlags::HEAD_POSE.union(CapabilityFlags::PRIMARY_CONTROLLER_POSE),
    };
    let hello = |version| Envelope {
        version,
        session_id: SessionId::new(0),
        message: Message::ClientHello(ClientHello {
            sequence: Sequence::new(0),
            version,
            client_name: "tracking-only",
            capabilities: tracking_only,
        }),
    };
    let mut bytes = [0_u8; 256];
    let written = encode_message(&hello(VERSION), &mut bytes)
        .expect("v0.4 tracking-only endpoints need not claim a codec");
    assert_eq!(
        decode_message(&bytes[..written])
            .expect("tracking-only hello decodes")
            .message,
        hello(VERSION).message
    );

    let legacy = ProtocolVersion::new(PROTOCOL_MAJOR, 3);
    assert_eq!(
        encode_message(&hello(legacy), &mut bytes),
        Err(EncodeError::InvalidField("capabilities.codecs"))
    );
    let no_function = EndpointCapabilities {
        features: CapabilityFlags::NONE,
        ..tracking_only
    };
    let invalid = Envelope {
        version: VERSION,
        session_id: SessionId::new(0),
        message: Message::ClientHello(ClientHello {
            sequence: Sequence::new(0),
            version: VERSION,
            client_name: "empty",
            capabilities: no_function,
        }),
    };
    assert_eq!(
        encode_message(&invalid, &mut bytes),
        Err(EncodeError::InvalidField("capabilities.codecs"))
    );
}

#[test]
fn clock_domains_and_timestamp_order_are_validated() {
    let invalid_request = Envelope {
        version: VERSION,
        session_id: SESSION,
        message: Message::ClockSyncRequest(ClockSyncRequest {
            sequence: Sequence::new(1),
            t1: TimestampNs::new(ClockDomain::Pc, 10),
        }),
    };
    assert_eq!(
        encode_message(&invalid_request, &mut [0_u8; 128]),
        Err(EncodeError::InvalidField("clock_sync_request.t1"))
    );

    let invalid_response = Envelope {
        version: VERSION,
        session_id: SESSION,
        message: Message::ClockSyncResponse(ClockSyncResponse {
            sequence: Sequence::new(1),
            t1: TimestampNs::new(ClockDomain::Headset, 10),
            t2: TimestampNs::new(ClockDomain::Pc, 30),
            t3: TimestampNs::new(ClockDomain::Pc, 20),
        }),
    };
    assert_eq!(
        encode_message(&invalid_response, &mut [0_u8; 128]),
        Err(EncodeError::InvalidField("clock_sync_response.t3"))
    );
}

#[test]
fn invalid_realtime_values_and_fragment_ranges_are_rejected() {
    let mut tracking = match messages()[6] {
        Message::Tracking(value) => value,
        _ => unreachable!("sample index is tracking"),
    };
    tracking.controllers[0]
        .as_mut()
        .expect("left controller exists")
        .trigger = f32::NAN;
    assert_eq!(
        encode_message(
            &Envelope {
                version: VERSION,
                session_id: SESSION,
                message: Message::Tracking(tracking),
            },
            &mut [0_u8; 512],
        ),
        Err(EncodeError::InvalidField("tracking.controller.analog"))
    );

    let mut video = match messages()[10] {
        Message::Video(value) => value,
        _ => unreachable!("sample index is video"),
    };
    video.fragment_offset = video.encoded_frame_len;
    assert_eq!(
        encode_message(
            &Envelope {
                version: VERSION,
                session_id: SESSION,
                message: Message::Video(video),
            },
            &mut [0_u8; 2_048],
        ),
        Err(EncodeError::InvalidField("video.fragment_offset"))
    );
}

#[test]
fn maximum_video_fragment_fits_exactly_and_larger_data_is_rejected() {
    let maximum_payload = [0x5a; MAX_VIDEO_DATA_BYTES];
    let packet = VideoPacket {
        sequence: Sequence::new(9),
        stream_id: stream_id(),
        metadata: frame_metadata(),
        packet_index: 0,
        packet_count: 1,
        fragment_offset: 0,
        encoded_frame_len: MAX_VIDEO_DATA_BYTES as u32,
        payload: &maximum_payload,
    };
    let mut bytes = vec![0_u8; HEADER_LEN + MAX_VIDEO_PAYLOAD_BYTES];
    let written = encode_message(
        &Envelope {
            version: VERSION,
            session_id: SESSION,
            message: Message::Video(packet),
        },
        &mut bytes,
    )
    .expect("maximum video fragment must fit the documented limit");
    assert_eq!(written, HEADER_LEN + MAX_VIDEO_PAYLOAD_BYTES);
    assert!(matches!(
        decode_message(&bytes),
        Ok(Envelope {
            message: Message::Video(_),
            ..
        })
    ));

    let oversized_payload = [0_u8; MAX_VIDEO_DATA_BYTES + 1];
    let oversized = VideoPacket {
        encoded_frame_len: oversized_payload.len() as u32,
        payload: &oversized_payload,
        ..packet
    };
    assert_eq!(
        encode_message(
            &Envelope {
                version: VERSION,
                session_id: SESSION,
                message: Message::Video(oversized),
            },
            &mut [0_u8; 2_048],
        ),
        Err(EncodeError::InvalidField("video.payload"))
    );
}

#[test]
fn unknown_enum_values_are_rejected_without_panicking() {
    let original = envelope(messages()[7]);
    let mut bytes = [0_u8; 128];
    let written = encode_message(&original, &mut bytes).expect("disconnect must encode");
    bytes[HEADER_LEN + 4] = u8::MAX;

    assert_eq!(
        decode_message(&bytes[..written]),
        Err(DecodeError::InvalidField("disconnect.reason"))
    );
}

#[test]
fn parser_handles_adversarial_bounded_inputs_without_panicking() {
    let mut state = 0x9e37_79b9_u32;
    let mut bytes = vec![0_u8; HEADER_LEN + MAX_SOURCE_LIST_PAYLOAD_BYTES];

    for iteration in 0..8_192_usize {
        for byte in &mut bytes {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            *byte = state as u8;
        }

        bytes[..4].copy_from_slice(&PROTOCOL_MAGIC);
        bytes[4..6].copy_from_slice(&PROTOCOL_MAJOR.to_le_bytes());
        bytes[6..8].copy_from_slice(&PROTOCOL_MINOR.to_le_bytes());
        let message_type = u8::try_from(iteration % 32 + 1).expect("message tag fits in u8");
        bytes[8] = message_type;
        bytes[9..12].fill(0);
        let maximum = match message_type {
            6 => MAX_TRACKING_PAYLOAD_BYTES,
            10 => MAX_VIDEO_PAYLOAD_BYTES,
            17 => MAX_VIDEO_SHARD_PAYLOAD_BYTES,
            19 => MAX_SETTINGS_SNAPSHOT_PAYLOAD_BYTES,
            22 => MAX_SOURCE_LIST_PAYLOAD_BYTES,
            29 => MAX_MOTION_FIELD_CHUNK_PAYLOAD_BYTES,
            31 => MAX_AUDIO_PACKET_PAYLOAD_BYTES,
            _ => MAX_CONTROL_PAYLOAD_BYTES,
        };
        let payload_len = usize::try_from(state).expect("u32 fits in usize") % (maximum + 1);
        bytes[12..16].copy_from_slice(
            &u32::try_from(payload_len)
                .expect("protocol limit fits in u32")
                .to_le_bytes(),
        );
        let session = if message_type == 1 { 0_u128 } else { 1_u128 };
        bytes[16..32].copy_from_slice(&session.to_le_bytes());

        let _ = decode_message(&bytes[..HEADER_LEN + payload_len]);
    }
}

#[test]
fn client_telemetry_validates_ordering_and_clock_domain() {
    let valid = match messages()[15] {
        Message::ClientTelemetry(v) => v,
        _ => unreachable!("index 15 is ClientTelemetry"),
    };
    let mut buf = [0_u8; HEADER_LEN + MAX_CONTROL_PAYLOAD_BYTES];
    let n = encode_message(&envelope(Message::ClientTelemetry(valid)), &mut buf).unwrap();
    assert_eq!(
        decode_message(&buf[..n]),
        Ok(envelope(Message::ClientTelemetry(valid)))
    );

    let bad_domain = ClientTelemetry {
        observed_time: TimestampNs::new(ClockDomain::Pc, 1),
        ..valid
    };
    assert_eq!(
        encode_message(&envelope(Message::ClientTelemetry(bad_domain)), &mut buf),
        Err(EncodeError::InvalidField("client_telemetry.observed_time"))
    );

    let bad_quantiles = ClientTelemetry {
        decode: TelemetryQuantiles {
            total_observations: 1,
            retained_observations: 1,
            minimum_ns: 20,
            p50_ns: 10,
            p95_ns: 10,
            maximum_ns: 20,
        },
        ..valid
    };
    assert_eq!(
        encode_message(&envelope(Message::ClientTelemetry(bad_quantiles)), &mut buf),
        Err(EncodeError::InvalidField("client_telemetry.quantiles"))
    );
}

#[test]
fn video_shard_fits_lan_datagram_and_metadata_roundtrips() {
    let mut meta_buf = [0_u8; FRAME_METADATA_LEN];
    let meta = frame_metadata();
    encode_frame_metadata(meta, &mut meta_buf).expect("frame metadata encodes cleanly");
    assert_eq!(decode_frame_metadata(&meta_buf), Ok(meta));

    let max_shard = [0xab_u8; MAX_VIDEO_SHARD_BYTES];
    let packet = VideoShardPacket {
        sequence: Sequence::new(100),
        stream_id: stream_id(),
        frame_id: meta.frame_id,
        config_revision: meta.config_revision,
        target_display_time: meta.target_display_time,
        flags: meta.flags,
        payload_total_len: (MAX_VIDEO_SHARD_BYTES * 2 + 7) as u32,
        shard_bytes: MAX_VIDEO_SHARD_BYTES as u16,
        data_shards: 3,
        parity_shards: 1,
        group_size: 3,
        shard_index: 0,
        payload: &max_shard,
    };
    let mut datagram = [0_u8; LAN_DATAGRAM_BYTES];
    let n = encode_message(
        &Envelope {
            version: VERSION,
            session_id: SESSION,
            message: Message::VideoShard(packet),
        },
        &mut datagram,
    )
    .expect("maximum compact shard fits in 1420 B LAN datagram");
    assert_eq!(n, LAN_DATAGRAM_BYTES);
    assert!(matches!(
        decode_message(&datagram),
        Ok(Envelope {
            message: Message::VideoShard(decoded),
            ..
        }) if decoded == packet
    ));

    let too_many_parity = VideoShardPacket {
        parity_shards: 4,
        ..packet
    };
    assert_eq!(
        encode_message(
            &Envelope {
                version: VERSION,
                session_id: SESSION,
                message: Message::VideoShard(too_many_parity),
            },
            &mut [0_u8; 2_048],
        ),
        Err(EncodeError::InvalidField("video_shard.parity_shards"))
    );

    let mismatched_group = VideoShardPacket {
        parity_shards: 2,
        ..packet
    };
    assert_eq!(
        encode_message(
            &Envelope {
                version: VERSION,
                session_id: SESSION,
                message: Message::VideoShard(mismatched_group),
            },
            &mut [0_u8; 2_048],
        ),
        Err(EncodeError::InvalidField("video_shard.group_size"))
    );
}

/// RFC-0006: v0.5 senders used two parity grouping rules under identical
/// headers. A v0.5 reader must accept both shapes (so data shards survive),
/// while v0.6 and newer accept only the interleaved one.
#[test]
fn video_shard_parity_shape_rules_depend_on_negotiated_minor() {
    let v05 = ProtocolVersion::new(PROTOCOL_MAJOR, 5);
    let v06 = ProtocolVersion::new(PROTOCOL_MAJOR, 6);
    assert_eq!(snail_protocol::INTERLEAVED_FEC_MINOR, 6);
    let meta = frame_metadata();
    let shard = [0x5a_u8; MAX_VIDEO_SHARD_BYTES];
    // 12 data shards. Legacy contiguous: groups of 5 -> 3 parity shards.
    // Interleaved with 3 parity shards would require group_size = 4.
    let legacy = VideoShardPacket {
        sequence: Sequence::new(7),
        stream_id: stream_id(),
        frame_id: meta.frame_id,
        config_revision: meta.config_revision,
        target_display_time: meta.target_display_time,
        flags: meta.flags,
        payload_total_len: (MAX_VIDEO_SHARD_BYTES * 12) as u32,
        shard_bytes: MAX_VIDEO_SHARD_BYTES as u16,
        data_shards: 12,
        parity_shards: 3,
        group_size: 5,
        shard_index: 0,
        payload: &shard,
    };
    let interleaved = VideoShardPacket {
        group_size: 4,
        ..legacy
    };
    let encode = |version, packet| {
        let mut buf = [0_u8; LAN_DATAGRAM_BYTES];
        encode_message(
            &Envelope {
                version,
                session_id: SESSION,
                message: Message::VideoShard(packet),
            },
            &mut buf,
        )
        .map(|n| buf[..n].to_vec())
    };

    for packet in [legacy, interleaved] {
        let bytes = encode(v05, packet).expect("v0.5 accepts both parity shapes");
        assert!(matches!(
            decode_message(&bytes),
            Ok(Envelope { version, message: Message::VideoShard(decoded), .. })
                if version == v05 && decoded == packet
        ));
    }

    assert!(encode(v06, interleaved).is_ok());
    assert_eq!(
        encode(v06, legacy),
        Err(EncodeError::InvalidField("video_shard.group_size"))
    );
    // A v0.6 reader also rejects the legacy shape on the wire.
    let mut bytes = encode(v05, legacy).unwrap();
    bytes[6..8].copy_from_slice(&6_u16.to_le_bytes());
    assert_eq!(
        decode_message(&bytes),
        Err(DecodeError::InvalidField("video_shard.group_size"))
    );
}

/// Fixed bytes for a `ServerHello` selecting v0.5, as an exact-version v0.5
/// client requires: envelope minor and accepted minor are both 5.
#[test]
fn server_hello_can_be_encoded_in_an_older_negotiated_minor() {
    let v05 = ProtocolVersion::new(PROTOCOL_MAJOR, 5);
    let hello = ServerHello {
        sequence: Sequence::new(1),
        accepted_version: v05,
        session_id: SESSION,
        capabilities: EndpointCapabilities {
            limits: Capabilities::new(2_560, 1_440, 90_000, 100_000_000).unwrap(),
            codecs: CodecSet::EMPTY.with(CodecId::AVC),
            features: CapabilityFlags::HEAD_POSE,
        },
    };
    let mut buf = [0_u8; HEADER_LEN + MAX_CONTROL_PAYLOAD_BYTES];
    let n = encode_message(
        &Envelope {
            version: v05,
            session_id: SESSION,
            message: Message::ServerHello(hello),
        },
        &mut buf,
    )
    .unwrap();
    assert_eq!(&buf[0..4], &PROTOCOL_MAGIC);
    assert_eq!(&buf[4..8], &[0, 0, 5, 0], "envelope major 0, minor 5");
    // ServerHello payload: sequence u32, then accepted major/minor.
    assert_eq!(&buf[HEADER_LEN + 4..HEADER_LEN + 8], &[0, 0, 5, 0]);
    let decoded = decode_message(&buf[..n]).unwrap();
    assert_eq!(decoded.version, v05);
    assert_eq!(decoded.message, Message::ServerHello(hello));

    // An envelope/accepted mismatch is never valid.
    assert!(encode_message(
        &Envelope {
            version: ProtocolVersion::new(PROTOCOL_MAJOR, 6),
            session_id: SESSION,
            message: Message::ServerHello(hello),
        },
        &mut buf,
    )
    .is_err());
}
