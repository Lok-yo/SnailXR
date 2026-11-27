//! LAN discovery contract (UX-6): fixed byte vectors for the probe and the
//! beacon, forward compatibility and rejection of malformed datagrams.

use snail_protocol::{
    decode_discovery, encode_discovery, DiscoveryError, DiscoveryPacket, DiscoveryProbe,
    ProtocolWindow, ServerBeacon, BEACON_FIXED_LEN, DISCOVERY_HEADER_LEN,
    MAX_DISCOVERY_DATAGRAM_BYTES, MAX_SERVER_NAME_BYTES, OLDEST_NEGOTIATED_MINOR, PROTOCOL_MAJOR,
    PROTOCOL_MINOR,
};

const WINDOW: ProtocolWindow = ProtocolWindow {
    major: 0,
    oldest_minor: 5,
    newest_minor: 7,
};

const PROBE_BYTES: [u8; 16] = [
    b'S', b'N', b'X', b'D', // magic
    1,    // format
    1,    // kind: probe
    0, 0, // flags
    0, 0, // major
    5, 0, // oldest minor
    7, 0, // newest minor
    0, 0, // reserved
];

const SERVER_ID: [u8; 16] = [
    0x10, 0x11, 0x12, 0x13, 0x14, 0x15, 0x16, 0x17, 0x18, 0x19, 0x1a, 0x1b, 0x1c, 0x1d, 0x1e, 0x1f,
];

fn beacon(busy: bool, name: &str) -> ServerBeacon<'_> {
    ServerBeacon {
        window: WINDOW,
        server_id: SERVER_ID,
        control_port: 39_451,
        realtime_port: 39_452,
        busy,
        name,
    }
}

fn beacon_bytes(flags: u8, name: &[u8]) -> Vec<u8> {
    let mut bytes = vec![
        b'S', b'N', b'X', b'D', 1, 2, flags, 0, 0, 0, 5, 0, 7, 0, 0, 0,
    ];
    bytes.extend_from_slice(&SERVER_ID);
    bytes.extend_from_slice(&[0x1b, 0x9a, 0x1c, 0x9a]); // 39451, 39452
    bytes.push(name.len() as u8);
    bytes.extend_from_slice(name);
    bytes
}

#[test]
fn current_window_is_the_negotiation_window() {
    assert_eq!(
        ProtocolWindow::current(),
        ProtocolWindow {
            major: PROTOCOL_MAJOR,
            oldest_minor: OLDEST_NEGOTIATED_MINOR,
            newest_minor: PROTOCOL_MINOR,
        }
    );
}

#[test]
fn probe_has_a_fixed_layout() {
    let mut out = [0; MAX_DISCOVERY_DATAGRAM_BYTES];
    let probe = DiscoveryPacket::Probe(DiscoveryProbe { window: WINDOW });
    let length = encode_discovery(&probe, &mut out).unwrap();
    assert_eq!(length, DISCOVERY_HEADER_LEN);
    assert_eq!(out[..length], PROBE_BYTES);
    assert_eq!(decode_discovery(&PROBE_BYTES), Ok(probe));
}

#[test]
fn beacon_has_a_fixed_layout() {
    let mut out = [0; MAX_DISCOVERY_DATAGRAM_BYTES];
    for (busy, flags) in [(false, 0), (true, 1)] {
        let packet = DiscoveryPacket::Beacon(beacon(busy, "desk-pc"));
        let length = encode_discovery(&packet, &mut out).unwrap();
        let expected = beacon_bytes(flags, b"desk-pc");
        assert_eq!(length, BEACON_FIXED_LEN + 7);
        assert_eq!(out[..length], expected[..]);
        assert_eq!(decode_discovery(&expected), Ok(packet));
    }
}

#[test]
fn newer_formats_may_append_fields_and_flags() {
    // Format 2 with an unknown flag bit, a reserved value and a suffix: the
    // fields this build knows still decode.
    let mut bytes = beacon_bytes(0b1000_0001, "Escritorio ñ".as_bytes());
    bytes[4] = 2;
    bytes[14] = 0xaa;
    bytes.extend_from_slice(&[9, 9, 9, 9]);
    let DiscoveryPacket::Beacon(decoded) = decode_discovery(&bytes).unwrap() else {
        panic!("beacon expected");
    };
    assert!(decoded.busy);
    assert_eq!(decoded.name, "Escritorio ñ");
    assert_eq!(decoded.control_port, 39_451);

    let mut probe = PROBE_BYTES.to_vec();
    probe[4] = 7;
    probe.extend_from_slice(&[1, 2, 3]);
    assert!(matches!(
        decode_discovery(&probe),
        Ok(DiscoveryPacket::Probe(_))
    ));
}

#[test]
fn malformed_datagrams_are_rejected() {
    let good = beacon_bytes(0, b"pc");
    assert_eq!(
        decode_discovery(b"SNXR not discovery"),
        Err(DiscoveryError::NotDiscovery)
    );
    assert_eq!(decode_discovery(b"SN"), Err(DiscoveryError::NotDiscovery));
    assert_eq!(
        decode_discovery(&PROBE_BYTES[..15]),
        Err(DiscoveryError::Truncated)
    );
    assert_eq!(
        decode_discovery(&good[..good.len() - 1]),
        Err(DiscoveryError::Truncated)
    );
    assert_eq!(
        decode_discovery(&good[..BEACON_FIXED_LEN - 1]),
        Err(DiscoveryError::Truncated)
    );

    let mut format_zero = PROBE_BYTES;
    format_zero[4] = 0;
    assert_eq!(
        decode_discovery(&format_zero),
        Err(DiscoveryError::InvalidFormat)
    );
    let mut unknown_kind = PROBE_BYTES;
    unknown_kind[5] = 9;
    assert_eq!(
        decode_discovery(&unknown_kind),
        Err(DiscoveryError::UnknownKind(9))
    );
    let mut empty_window = PROBE_BYTES;
    empty_window[10] = 8;
    assert_eq!(
        decode_discovery(&empty_window),
        Err(DiscoveryError::InvalidWindow)
    );

    let mut zero_port = good.clone();
    zero_port[32..34].fill(0);
    assert_eq!(
        decode_discovery(&zero_port),
        Err(DiscoveryError::InvalidPort)
    );
    for name in [&b""[..], b"\xff\xfe", b"pc\x1b[2J"] {
        assert_eq!(
            decode_discovery(&beacon_bytes(0, name)),
            Err(DiscoveryError::InvalidName),
            "{name:?}"
        );
    }
    let mut oversized = good;
    oversized.resize(MAX_DISCOVERY_DATAGRAM_BYTES + 1, 0);
    assert_eq!(decode_discovery(&oversized), Err(DiscoveryError::TooLarge));
}

#[test]
fn encoder_refuses_what_the_decoder_would_reject() {
    let mut out = [0; MAX_DISCOVERY_DATAGRAM_BYTES];
    let long = "x".repeat(MAX_SERVER_NAME_BYTES + 1);
    assert_eq!(
        encode_discovery(&DiscoveryPacket::Beacon(beacon(false, &long)), &mut out),
        Err(DiscoveryError::InvalidName)
    );
    let longest = "x".repeat(MAX_SERVER_NAME_BYTES);
    let length =
        encode_discovery(&DiscoveryPacket::Beacon(beacon(false, &longest)), &mut out).unwrap();
    assert_eq!(length, BEACON_FIXED_LEN + MAX_SERVER_NAME_BYTES);

    let mut zero_port = beacon(false, "pc");
    zero_port.realtime_port = 0;
    assert_eq!(
        encode_discovery(&DiscoveryPacket::Beacon(zero_port), &mut out),
        Err(DiscoveryError::InvalidPort)
    );
    let probe = DiscoveryPacket::Probe(DiscoveryProbe {
        window: ProtocolWindow {
            major: 0,
            oldest_minor: 7,
            newest_minor: 5,
        },
    });
    assert_eq!(
        encode_discovery(&probe, &mut out),
        Err(DiscoveryError::InvalidWindow)
    );
    assert_eq!(
        encode_discovery(
            &DiscoveryPacket::Beacon(beacon(false, "pc")),
            &mut out[..20]
        ),
        Err(DiscoveryError::BufferTooSmall)
    );
}
