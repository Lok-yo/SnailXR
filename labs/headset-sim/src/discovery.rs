//! LAN / localhost discovery for SnailXR servers (`SNXD` beacons & probes).

use std::collections::BTreeMap;
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
use std::time::{Duration, Instant};

use snail_protocol::{
    decode_discovery, encode_discovery, DiscoveryPacket, DiscoveryProbe, ProtocolVersion,
    ProtocolWindow, DISCOVERY_PORT, MAX_DISCOVERY_DATAGRAM_BYTES,
};

/// Parameters controlling server discovery on UDP `SNXD`.
#[derive(Clone, Debug)]
pub struct DiscoveryQuery {
    /// Discovery UDP port (defaults to [`DISCOVERY_PORT`], 39450).
    pub port: u16,
    /// Local IP address to bind the discovery socket on.
    pub bind_ip: IpAddr,
    /// Maximum time to listen for beacons.
    pub timeout: Duration,
    /// Interval between active [`ClientProbe`] broadcasts/unicasts.
    pub probe_interval: Duration,
    /// Send broadcast probes to `255.255.255.255:<port>`.
    pub broadcast: bool,
    /// Explicit unicast probe targets (defaults to `127.0.0.1:<port>` when empty).
    pub unicast_targets: Vec<SocketAddr>,
    /// Stop early once this many matching compatible servers are discovered.
    pub max_results: Option<usize>,
    /// Optional substring filter (case-insensitive) against server name.
    pub name_filter: Option<String>,
    /// Optional exact 16-byte server ID filter.
    pub server_id_filter: Option<[u8; 16]>,
    /// Whether to include servers marked `busy = true`.
    pub include_busy: bool,
}

impl Default for DiscoveryQuery {
    fn default() -> Self {
        Self {
            port: DISCOVERY_PORT,
            bind_ip: IpAddr::V4(Ipv4Addr::UNSPECIFIED),
            timeout: Duration::from_secs(2),
            probe_interval: Duration::from_millis(250),
            broadcast: true,
            unicast_targets: Vec::new(),
            max_results: None,
            name_filter: None,
            server_id_filter: None,
            include_busy: true,
        }
    }
}

/// A SnailXR server discovered via `SNXD`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DiscoveredServer {
    pub server_id: [u8; 16],
    pub server_id_hex: String,
    pub name: String,
    pub control_addr: SocketAddr,
    pub realtime_addr: SocketAddr,
    pub control_port: u16,
    pub realtime_port: u16,
    pub window: ProtocolWindow,
    pub negotiated_version: Option<ProtocolVersion>,
    pub busy: bool,
    pub last_seen_ms: u64,
}

/// Format a 16-byte server ID as lowercase hex without separators.
pub fn format_server_id_hex(server_id: &[u8; 16]) -> String {
    let mut out = String::with_capacity(32);
    for byte in server_id {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

/// Parse a 32-hex-char server ID (ignoring optional dashes/colons).
pub fn parse_server_id_hex(input: &str) -> Result<[u8; 16], String> {
    let clean: String = input.chars().filter(|c| *c != '-' && *c != ':').collect();
    if clean.len() != 32 {
        return Err(format!(
            "server_id must be 32 hex chars (got {})",
            clean.len()
        ));
    }
    let mut out = [0u8; 16];
    let (pairs, _) = clean.as_bytes().as_chunks::<2>();
    for (idx, chunk) in pairs.iter().enumerate() {
        let s = std::str::from_utf8(chunk).map_err(|_| "invalid UTF-8 in server_id".to_string())?;
        out[idx] = u8::from_str_radix(s, 16)
            .map_err(|e| format!("invalid hex byte '{s}' in server_id: {e}"))?;
    }
    Ok(out)
}

/// Activa probes & passive beacon listening for SnailXR servers.
pub fn discover_servers(query: &DiscoveryQuery) -> io::Result<Vec<DiscoveredServer>> {
    // Bind an ephemeral port rather than `query.port` so client discovery never
    // steals the server's well-known `DISCOVERY_PORT` while `snail-server` starts up.
    let socket = UdpSocket::bind(SocketAddr::new(query.bind_ip, 0))?;
    let _ = socket.set_broadcast(query.broadcast);
    socket.set_nonblocking(true)?;

    let mut probe_buf = [0u8; MAX_DISCOVERY_DATAGRAM_BYTES];
    let probe_len = encode_discovery(
        &DiscoveryPacket::Probe(DiscoveryProbe {
            window: ProtocolWindow::current(),
        }),
        &mut probe_buf,
    )
    .map_err(|e| io::Error::other(format!("encode discovery probe failed: {e:?}")))?;
    let probe_bytes = &probe_buf[..probe_len];

    let mut targets = if query.unicast_targets.is_empty() {
        vec![SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), query.port)]
    } else {
        query.unicast_targets.clone()
    };
    if query.broadcast {
        let bcast = SocketAddr::new(IpAddr::V4(Ipv4Addr::BROADCAST), query.port);
        if !targets.contains(&bcast) {
            targets.push(bcast);
        }
    }

    let start = Instant::now();
    let deadline = start + query.timeout;
    let probe_interval = query.probe_interval.max(Duration::from_millis(50));
    let mut next_probe = start;
    let mut recv_buf = [0u8; MAX_DISCOVERY_DATAGRAM_BYTES];
    let client_window = ProtocolWindow::current();

    type Key = (IpAddr, [u8; 16], u16);
    let mut found: BTreeMap<Key, DiscoveredServer> = BTreeMap::new();

    loop {
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        if now >= next_probe {
            for target in &targets {
                let _ = socket.send_to(probe_bytes, target);
            }
            next_probe = now + probe_interval;
        }

        loop {
            match socket.recv_from(&mut recv_buf) {
                Ok((len, src)) => {
                    if let Ok(DiscoveryPacket::Beacon(beacon)) = decode_discovery(&recv_buf[..len])
                    {
                        if !query.include_busy && beacon.busy {
                            continue;
                        }
                        if let Some(expected_id) = query.server_id_filter {
                            if beacon.server_id != expected_id {
                                continue;
                            }
                        }
                        if let Some(ref filter) = query.name_filter {
                            if !beacon
                                .name
                                .to_ascii_lowercase()
                                .contains(&filter.to_ascii_lowercase())
                            {
                                continue;
                            }
                        }
                        let negotiated_version = client_window.newest_common(beacon.window);
                        let control_addr = SocketAddr::new(src.ip(), beacon.control_port);
                        let realtime_addr = SocketAddr::new(src.ip(), beacon.realtime_port);
                        let entry = DiscoveredServer {
                            server_id: beacon.server_id,
                            server_id_hex: format_server_id_hex(&beacon.server_id),
                            name: beacon.name.to_owned(),
                            control_addr,
                            realtime_addr,
                            control_port: beacon.control_port,
                            realtime_port: beacon.realtime_port,
                            window: beacon.window,
                            negotiated_version,
                            busy: beacon.busy,
                            last_seen_ms: start.elapsed().as_millis() as u64,
                        };
                        found.insert((src.ip(), beacon.server_id, beacon.control_port), entry);
                    }
                }
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => break,
                Err(err) => return Err(err),
            }
        }

        if let Some(limit) = query.max_results {
            let compatible_count = found
                .values()
                .filter(|s| s.negotiated_version.is_some())
                .count();
            if compatible_count >= limit {
                break;
            }
        }

        std::thread::sleep(Duration::from_millis(20));
    }

    let mut out: Vec<DiscoveredServer> = found.into_values().collect();
    out.sort_by(|a, b| {
        a.busy
            .cmp(&b.busy)
            .then_with(|| {
                b.negotiated_version
                    .is_some()
                    .cmp(&a.negotiated_version.is_some())
            })
            .then_with(|| a.last_seen_ms.cmp(&b.last_seen_ms))
            .then_with(|| a.name.cmp(&b.name))
    });
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use snail_protocol::ServerBeacon;

    #[test]
    fn server_id_hex_round_trips() {
        let id = [
            0x01, 0x23, 0x45, 0x67, 0x89, 0xab, 0xcd, 0xef, 0x10, 0x32, 0x54, 0x76, 0x98, 0xba,
            0xdc, 0xfe,
        ];
        let hex = format_server_id_hex(&id);
        assert_eq!(hex, "0123456789abcdef1032547698badcfe");
        assert_eq!(parse_server_id_hex(&hex).unwrap(), id);
        assert_eq!(
            parse_server_id_hex("01234567-89ab-cdef-1032-547698badcfe").unwrap(),
            id
        );
        assert!(parse_server_id_hex("abcd").is_err());
    }

    #[test]
    fn discovers_responding_beacon_on_loopback() {
        let server_sock =
            UdpSocket::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)).unwrap();
        let port = server_sock.local_addr().unwrap().port();
        server_sock
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();

        let server_id = [0x42; 16];
        let handle = std::thread::spawn(move || {
            let mut buf = [0u8; MAX_DISCOVERY_DATAGRAM_BYTES];
            let (len, from) = server_sock.recv_from(&mut buf).unwrap();
            let pkt = decode_discovery(&buf[..len]).unwrap();
            assert!(matches!(pkt, DiscoveryPacket::Probe(_)));
            let mut reply = [0u8; MAX_DISCOVERY_DATAGRAM_BYTES];
            let reply_len = encode_discovery(
                &DiscoveryPacket::Beacon(ServerBeacon {
                    window: ProtocolWindow::current(),
                    server_id,
                    control_port: 39_500,
                    realtime_port: 39_501,
                    busy: false,
                    name: "sim-test-server",
                }),
                &mut reply,
            )
            .unwrap();
            server_sock.send_to(&reply[..reply_len], from).unwrap();
        });

        let query = DiscoveryQuery {
            port: 0,
            bind_ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
            timeout: Duration::from_secs(2),
            probe_interval: Duration::from_millis(50),
            broadcast: false,
            unicast_targets: vec![SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port)],
            max_results: Some(1),
            ..DiscoveryQuery::default()
        };

        let found = discover_servers(&query).unwrap();
        handle.join().unwrap();

        assert_eq!(found.len(), 1);
        assert_eq!(found[0].name, "sim-test-server");
        assert_eq!(found[0].server_id, server_id);
        assert_eq!(found[0].control_port, 39_500);
        assert_eq!(found[0].realtime_port, 39_501);
        assert!(found[0].negotiated_version.is_some());
    }
}
