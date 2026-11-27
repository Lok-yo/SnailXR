//! LAN discovery of SnailXR PCs (UX-6).
//!
//! One thread owns a UDP socket on [`DISCOVERY_PORT`]. Every
//! [`DiscoveryConfig::probe_interval`] it broadcasts a [`DiscoveryProbe`]; PCs
//! answer with a unicast [`ServerBeacon`] and also broadcast one every second.
//! Either is enough, so discovery works whether or not Android delivers
//! incoming broadcasts to the app.
//!
//! The thread is the only writer of the server table. Readers (the menu's
//! Connect screen in UX-9) check [`DiscoveryHandle::revision`], one atomic
//! load, and lock only when it changed. The revision moves when a PC appears,
//! disappears or changes what it announces — not on every beacon.

use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use snail_protocol::{
    decode_discovery, encode_discovery, DiscoveryPacket, DiscoveryProbe, ProtocolVersion,
    ProtocolWindow, ServerBeacon, DISCOVERY_PORT, MAX_DISCOVERY_DATAGRAM_BYTES,
};

use crate::settings::ServerEndpoints;

/// A PC is dropped after this long without a beacon (3 missed beacons).
pub(crate) const SERVER_EXPIRY: Duration = Duration::from_millis(3_500);
/// PCs kept at once; the one heard from least recently makes room.
pub(crate) const MAX_DISCOVERED_SERVERS: usize = 16;

const RECEIVE_TIMEOUT: Duration = Duration::from_millis(200);

/// One PC heard on the LAN.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct DiscoveredServer {
    pub name: String,
    pub server_id: [u8; 16],
    /// Datagram source address with the announced ports.
    pub endpoints: ServerEndpoints,
    pub window: ProtocolWindow,
    /// Version a connection would negotiate; `None` means incompatible.
    pub protocol: Option<ProtocolVersion>,
    /// Another headset is connected; a connection waits until it leaves.
    pub busy: bool,
    pub last_seen: Instant,
}

impl DiscoveredServer {
    fn from_beacon(beacon: &ServerBeacon<'_>, source: IpAddr, now: Instant) -> Self {
        Self {
            name: beacon.name.to_owned(),
            server_id: beacon.server_id,
            endpoints: ServerEndpoints {
                control: SocketAddr::new(source, beacon.control_port),
                realtime: SocketAddr::new(source, beacon.realtime_port),
            },
            window: beacon.window,
            protocol: ProtocolWindow::current().newest_common(beacon.window),
            busy: beacon.busy,
            last_seen: now,
        }
    }

    /// Same announcement, ignoring when it was heard.
    fn announces_same(&self, other: &Self) -> bool {
        self.name == other.name
            && self.endpoints == other.endpoints
            && self.window == other.window
            && self.busy == other.busy
    }
}

/// What changed in the table, for the log.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum TableChange {
    Found(DiscoveredServer),
    Updated(DiscoveredServer),
    Lost(DiscoveredServer),
}

/// PCs keyed by `server_id`; the newest beacon of each wins.
#[derive(Debug, Default)]
pub(crate) struct ServerTable {
    servers: Vec<DiscoveredServer>,
}

impl ServerTable {
    /// Records a beacon. `None` when nothing a reader cares about changed.
    pub(crate) fn observe(
        &mut self,
        beacon: &ServerBeacon<'_>,
        source: IpAddr,
        now: Instant,
    ) -> Option<TableChange> {
        let server = DiscoveredServer::from_beacon(beacon, source, now);
        if let Some(known) = self
            .servers
            .iter_mut()
            .find(|known| known.server_id == server.server_id)
        {
            let same = known.announces_same(&server);
            *known = server;
            return (!same).then(|| TableChange::Updated(known.clone()));
        }
        if self.servers.len() >= MAX_DISCOVERED_SERVERS {
            if let Some(oldest) = self
                .servers
                .iter()
                .enumerate()
                .min_by_key(|(_, known)| known.last_seen)
                .map(|(index, _)| index)
            {
                self.servers.swap_remove(oldest);
            }
        }
        self.servers.push(server.clone());
        Some(TableChange::Found(server))
    }

    /// Drops PCs not heard from within [`SERVER_EXPIRY`].
    pub(crate) fn expire(&mut self, now: Instant) -> Vec<TableChange> {
        let mut lost = Vec::new();
        self.servers.retain(|server| {
            let alive = now.saturating_duration_since(server.last_seen) < SERVER_EXPIRY;
            if !alive {
                lost.push(TableChange::Lost(server.clone()));
            }
            alive
        });
        lost
    }

    /// Compatible PCs first, then by name.
    pub(crate) fn sorted(&self) -> Vec<DiscoveredServer> {
        let mut servers = self.servers.clone();
        servers.sort_by(|a, b| {
            (a.protocol.is_none(), &a.name, a.endpoints.control).cmp(&(
                b.protocol.is_none(),
                &b.name,
                b.endpoints.control,
            ))
        });
        servers
    }
}

#[derive(Debug, Default)]
struct Shared {
    revision: AtomicU64,
    servers: Mutex<Vec<DiscoveredServer>>,
}

/// Read side of the discovered PC list.
#[derive(Clone, Debug, Default)]
pub(crate) struct DiscoveryHandle {
    shared: Arc<Shared>,
}

#[cfg_attr(not(test), allow(dead_code))]
impl DiscoveryHandle {
    /// Moves whenever [`DiscoveryHandle::servers`] would return something else.
    pub(crate) fn revision(&self) -> u64 {
        self.shared.revision.load(Ordering::Acquire)
    }

    /// PCs heard recently: compatible ones first, then by name.
    pub(crate) fn servers(&self) -> Vec<DiscoveredServer> {
        self.shared
            .servers
            .lock()
            .map(|servers| servers.clone())
            .unwrap_or_default()
    }

    fn publish(&self, table: &ServerTable) {
        if let Ok(mut servers) = self.shared.servers.lock() {
            *servers = table.sorted();
        }
        self.shared.revision.fetch_add(1, Ordering::AcqRel);
    }
}

/// Where to listen and whom to probe.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct DiscoveryConfig {
    pub bind: SocketAddr,
    pub probe_targets: Vec<SocketAddr>,
    pub probe_interval: Duration,
}

impl DiscoveryConfig {
    /// `0.0.0.0:39450`, probing `255.255.255.255:39450` once per second.
    pub(crate) fn lan() -> Self {
        Self {
            bind: SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, DISCOVERY_PORT)),
            probe_targets: vec![SocketAddr::V4(SocketAddrV4::new(
                Ipv4Addr::BROADCAST,
                DISCOVERY_PORT,
            ))],
            probe_interval: Duration::from_secs(1),
        }
    }
}

/// Counters returned by [`DiscoveryListener::shutdown`].
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct DiscoveryReport {
    pub probes_sent: u64,
    pub probe_send_failures: u64,
    pub beacons_received: u64,
    /// Probes (ours or other headsets') and datagrams that are not discovery.
    pub ignored_datagrams: u64,
    /// The fixed port was taken, so only probe replies can arrive.
    pub fallback_port: bool,
}

/// Running discovery thread. Dropping it stops the thread.
pub(crate) struct DiscoveryListener {
    handle: DiscoveryHandle,
    stop: Arc<AtomicBool>,
    local: SocketAddr,
    thread: Option<JoinHandle<DiscoveryReport>>,
}

#[cfg_attr(not(test), allow(dead_code))]
impl DiscoveryListener {
    /// Binds `config.bind` (or, if that port is taken, any port: probe
    /// replies are unicast to it) and starts probing.
    pub(crate) fn start(config: DiscoveryConfig) -> io::Result<Self> {
        if config.probe_interval.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "probe interval must be nonzero",
            ));
        }
        let (socket, fallback_port) = match UdpSocket::bind(config.bind) {
            Ok(socket) => (socket, false),
            Err(error) if error.kind() == io::ErrorKind::AddrInUse => {
                (UdpSocket::bind(SocketAddr::new(config.bind.ip(), 0))?, true)
            }
            Err(error) => return Err(error),
        };
        socket.set_broadcast(true)?;
        socket.set_read_timeout(Some(RECEIVE_TIMEOUT.min(config.probe_interval)))?;
        let local = socket.local_addr()?;
        let handle = DiscoveryHandle::default();
        let stop = Arc::new(AtomicBool::new(false));
        let (thread_handle, thread_stop) = (handle.clone(), Arc::clone(&stop));
        let thread = thread::Builder::new()
            .name("snailxr-discovery".into())
            .spawn(move || {
                let mut report = run(&socket, &config, &thread_handle, &thread_stop);
                report.fallback_port = fallback_port;
                report
            })?;
        Ok(Self {
            handle,
            stop,
            local,
            thread: Some(thread),
        })
    }

    pub(crate) fn handle(&self) -> DiscoveryHandle {
        self.handle.clone()
    }

    pub(crate) const fn local_addr(&self) -> SocketAddr {
        self.local
    }

    /// Stops the thread and returns its counters.
    pub(crate) fn shutdown(mut self) -> DiscoveryReport {
        self.stop_and_join()
    }

    fn stop_and_join(&mut self) -> DiscoveryReport {
        self.stop.store(true, Ordering::Release);
        self.thread
            .take()
            .and_then(|thread| thread.join().ok())
            .unwrap_or_default()
    }
}

impl Drop for DiscoveryListener {
    fn drop(&mut self) {
        self.stop_and_join();
    }
}

fn run(
    socket: &UdpSocket,
    config: &DiscoveryConfig,
    handle: &DiscoveryHandle,
    stop: &AtomicBool,
) -> DiscoveryReport {
    let mut report = DiscoveryReport::default();
    let mut table = ServerTable::default();
    let mut probe = [0; MAX_DISCOVERY_DATAGRAM_BYTES];
    let probe_length = encode_discovery(
        &DiscoveryPacket::Probe(DiscoveryProbe {
            window: ProtocolWindow::current(),
        }),
        &mut probe,
    )
    .unwrap_or(0);
    let mut input = [0; MAX_DISCOVERY_DATAGRAM_BYTES];
    let mut next_probe = Instant::now();
    while !stop.load(Ordering::Acquire) {
        let now = Instant::now();
        if now >= next_probe {
            next_probe = now + config.probe_interval;
            for target in &config.probe_targets {
                match socket.send_to(&probe[..probe_length], target) {
                    Ok(_) => report.probes_sent += 1,
                    // No Wi-Fi yet, or the interface went away: try again later.
                    Err(_) => report.probe_send_failures += 1,
                }
            }
        }
        let mut changes = table.expire(now);
        // Timeouts, and ICMP errors Linux reports on the next receive.
        if let Ok((length, source)) = socket.recv_from(&mut input) {
            match decode_discovery(&input[..length]) {
                Ok(DiscoveryPacket::Beacon(beacon)) => {
                    report.beacons_received += 1;
                    changes.extend(table.observe(&beacon, source.ip(), Instant::now()));
                }
                Ok(DiscoveryPacket::Probe(_)) | Err(_) => report.ignored_datagrams += 1,
            }
        }
        if !changes.is_empty() {
            handle.publish(&table);
            for change in &changes {
                log_change(change);
            }
        }
    }
    report
}

fn log_change(change: &TableChange) {
    let (verb, server) = match change {
        TableChange::Found(server) => ("found", server),
        TableChange::Updated(server) => ("updated", server),
        TableChange::Lost(server) => ("lost", server),
    };
    log::info!(
        "SnailXR discovery: {verb} \"{}\" control={} realtime={} window={}.{}..{}.{} protocol={:?} busy={}",
        server.name,
        server.endpoints.control,
        server.endpoints.realtime,
        server.window.major,
        server.window.oldest_minor,
        server.window.major,
        server.window.newest_minor,
        server.protocol,
        server.busy
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use snail_protocol::{OLDEST_NEGOTIATED_MINOR, PROTOCOL_MAJOR, PROTOCOL_MINOR};

    fn beacon(id: u8, name: &str) -> ServerBeacon<'_> {
        ServerBeacon {
            window: ProtocolWindow::current(),
            server_id: [id; 16],
            control_port: 39_451,
            realtime_port: 39_452,
            busy: false,
            name,
        }
    }

    fn ip(last: u8) -> IpAddr {
        IpAddr::V4(Ipv4Addr::new(192, 168, 1, last))
    }

    #[test]
    fn table_reports_only_real_changes() {
        let mut table = ServerTable::default();
        let start = Instant::now();
        let Some(TableChange::Found(found)) = table.observe(&beacon(1, "desk"), ip(20), start)
        else {
            panic!("first beacon is new");
        };
        assert_eq!(
            found.endpoints.control,
            "192.168.1.20:39451".parse().unwrap()
        );
        assert_eq!(
            found.endpoints.realtime,
            "192.168.1.20:39452".parse().unwrap()
        );
        assert_eq!(
            found.protocol,
            Some(ProtocolVersion::new(PROTOCOL_MAJOR, PROTOCOL_MINOR))
        );

        // The same announcement only refreshes the timestamp.
        let later = start + Duration::from_secs(1);
        assert_eq!(table.observe(&beacon(1, "desk"), ip(20), later), None);
        assert!(table
            .expire(later + SERVER_EXPIRY - Duration::from_millis(1))
            .is_empty());

        let mut busy = beacon(1, "desk");
        busy.busy = true;
        assert!(matches!(
            table.observe(&busy, ip(20), later),
            Some(TableChange::Updated(server)) if server.busy
        ));
        // A new address (DHCP, another card) replaces the old one.
        assert!(matches!(
            table.observe(&busy, ip(21), later),
            Some(TableChange::Updated(server)) if server.endpoints.control.ip() == ip(21)
        ));

        let lost = table.expire(later + SERVER_EXPIRY);
        assert!(matches!(&lost[..], [TableChange::Lost(server)] if server.name == "desk"));
        assert!(table.sorted().is_empty());
    }

    #[test]
    fn incompatible_servers_are_listed_last() {
        let mut table = ServerTable::default();
        let now = Instant::now();
        let mut future = beacon(1, "aaa-future");
        future.window = ProtocolWindow {
            major: PROTOCOL_MAJOR,
            oldest_minor: PROTOCOL_MINOR + 1,
            newest_minor: PROTOCOL_MINOR + 2,
        };
        let mut old = beacon(2, "zzz-old");
        old.window = ProtocolWindow {
            major: PROTOCOL_MAJOR,
            oldest_minor: OLDEST_NEGOTIATED_MINOR,
            newest_minor: OLDEST_NEGOTIATED_MINOR,
        };
        table.observe(&future, ip(1), now);
        table.observe(&old, ip(2), now);
        table.observe(&beacon(3, "mmm"), ip(3), now);
        let sorted = table.sorted();
        let names: Vec<_> = sorted.iter().map(|server| server.name.as_str()).collect();
        assert_eq!(names, ["mmm", "zzz-old", "aaa-future"]);
        assert_eq!(
            sorted[1].protocol,
            Some(ProtocolVersion::new(
                PROTOCOL_MAJOR,
                OLDEST_NEGOTIATED_MINOR
            ))
        );
        assert_eq!(sorted[2].protocol, None);
    }

    #[test]
    fn a_full_table_forgets_the_stalest_server() {
        let mut table = ServerTable::default();
        let start = Instant::now();
        for id in 0..MAX_DISCOVERED_SERVERS as u8 {
            let seen = start + Duration::from_millis(u64::from(id));
            table.observe(&beacon(id, "pc"), ip(id), seen);
        }
        table.observe(&beacon(200, "new"), ip(200), start + Duration::from_secs(1));
        let servers = table.sorted();
        assert_eq!(servers.len(), MAX_DISCOVERED_SERVERS);
        assert!(servers.iter().all(|server| server.server_id != [0; 16]));
        assert!(servers.iter().any(|server| server.name == "new"));
    }

    /// A fake PC on loopback: answers probes and sends one unsolicited beacon.
    #[test]
    fn listener_finds_a_pc_by_probe_and_forgets_it() {
        let pc = UdpSocket::bind("127.0.0.1:0").unwrap();
        pc.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let listener = DiscoveryListener::start(DiscoveryConfig {
            bind: "127.0.0.1:0".parse().unwrap(),
            probe_targets: vec![pc.local_addr().unwrap()],
            probe_interval: Duration::from_millis(100),
        })
        .unwrap();
        let handle = listener.handle();
        assert!(handle.servers().is_empty());

        // Wait for a probe, then answer it like a PC would, plus noise.
        let mut buffer = [0; MAX_DISCOVERY_DATAGRAM_BYTES];
        let (length, headset) = pc.recv_from(&mut buffer).unwrap();
        assert_eq!(headset, listener.local_addr());
        assert!(matches!(
            decode_discovery(&buffer[..length]),
            Ok(DiscoveryPacket::Probe(probe)) if probe.window == ProtocolWindow::current()
        ));
        pc.send_to(b"SNXD garbage", headset).unwrap();
        let length =
            encode_discovery(&DiscoveryPacket::Beacon(beacon(9, "desk-pc")), &mut buffer).unwrap();
        pc.send_to(&buffer[..length], headset).unwrap();

        let deadline = Instant::now() + Duration::from_secs(5);
        while handle.revision() == 0 {
            assert!(Instant::now() < deadline, "PC never listed");
            thread::sleep(Duration::from_millis(10));
        }
        let servers = handle.servers();
        assert_eq!(servers.len(), 1);
        assert_eq!(servers[0].name, "desk-pc");
        assert_eq!(
            servers[0].endpoints.control,
            SocketAddr::new(pc.local_addr().unwrap().ip(), 39_451)
        );

        // No more beacons: the PC disappears after the expiry.
        let revision = handle.revision();
        let deadline = Instant::now() + SERVER_EXPIRY + Duration::from_secs(3);
        while !handle.servers().is_empty() {
            assert!(Instant::now() < deadline, "PC never expired");
            thread::sleep(Duration::from_millis(50));
        }
        assert!(handle.revision() > revision);

        let report = listener.shutdown();
        assert!(report.probes_sent >= 1);
        assert_eq!(report.beacons_received, 1);
        assert_eq!(report.ignored_datagrams, 1);
        assert!(!report.fallback_port);
    }

    #[test]
    fn product_config_uses_the_fixed_port_both_ways() {
        let config = DiscoveryConfig::lan();
        assert_eq!(config.bind.port(), DISCOVERY_PORT);
        assert!(config.bind.ip().is_unspecified());
        assert_eq!(
            config.probe_targets,
            [SocketAddr::new(Ipv4Addr::BROADCAST.into(), DISCOVERY_PORT)]
        );
        assert_eq!(config.probe_interval, Duration::from_secs(1));
    }

    #[test]
    fn a_taken_port_falls_back_to_probe_replies() {
        let taken = UdpSocket::bind("127.0.0.1:0").unwrap();
        let listener = DiscoveryListener::start(DiscoveryConfig {
            bind: taken.local_addr().unwrap(),
            probe_targets: Vec::new(),
            probe_interval: Duration::from_millis(100),
        })
        .unwrap();
        assert_ne!(listener.local_addr(), taken.local_addr().unwrap());
        assert!(listener.shutdown().fallback_port);
    }
}
