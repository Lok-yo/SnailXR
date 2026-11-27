//! LAN beacon of `snail-server serve` (UX-6).
//!
//! One thread owns a UDP socket on [`DISCOVERY_PORT`]. Every
//! [`BeaconConfig::interval`] it broadcasts a [`ServerBeacon`], and it answers
//! each headset [`DiscoveryProbe`] with a unicast beacon, so discovery also
//! works where the headset filters incoming broadcasts. Replies are capped per
//! second; nothing else is ever sent, and the socket never reads more than one
//! bounded datagram at a time.
//!
//! The beacon carries no address: the headset uses the datagram source.

use std::fs;
use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, UdpSocket};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use snail_protocol::{
    decode_discovery, encode_discovery, truncate_server_name, valid_server_name, DiscoveryPacket,
    ProtocolWindow, ServerBeacon, DISCOVERY_PORT, MAX_DISCOVERY_DATAGRAM_BYTES,
};

/// Probe replies allowed per second; probes beyond it are dropped.
pub const MAX_PROBE_REPLIES_PER_SECOND: u32 = 32;
/// Name used when the host name is unavailable or unusable.
pub const FALLBACK_SERVER_NAME: &str = "SnailXR PC";

const RECEIVE_TIMEOUT: Duration = Duration::from_millis(100);

/// What the beacon announces and where.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BeaconConfig {
    /// Local socket; probes arrive here and beacons leave from it.
    pub bind: SocketAddr,
    /// Broadcast destinations of the periodic beacon.
    pub broadcast: Vec<SocketAddr>,
    pub interval: Duration,
    /// 1–64 UTF-8 bytes without control characters.
    pub name: String,
    pub server_id: [u8; 16],
    pub control_port: u16,
    pub realtime_port: u16,
}

impl BeaconConfig {
    /// The product setup: `0.0.0.0:39450`, broadcast to `255.255.255.255:39450`
    /// once per second.
    pub fn lan(name: String, server_id: [u8; 16], control_port: u16, realtime_port: u16) -> Self {
        Self {
            bind: SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, DISCOVERY_PORT)),
            broadcast: vec![SocketAddr::V4(SocketAddrV4::new(
                Ipv4Addr::BROADCAST,
                DISCOVERY_PORT,
            ))],
            interval: Duration::from_secs(1),
            name,
            server_id,
            control_port,
            realtime_port,
        }
    }
}

/// Counters returned by [`BeaconService::shutdown`].
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct BeaconReport {
    /// Periodic broadcasts plus probe replies.
    pub beacons_sent: u64,
    /// Broadcasts or replies the kernel refused (no route, interface down…).
    pub send_failures: u64,
    pub probes_answered: u64,
    /// Probes dropped by [`MAX_PROBE_REPLIES_PER_SECOND`].
    pub probes_rate_limited: u64,
    /// Beacons of this or other servers, and datagrams that are not discovery.
    pub ignored_datagrams: u64,
}

/// Running beacon thread. Dropping it stops the thread.
pub struct BeaconService {
    stop: Arc<AtomicBool>,
    busy: Arc<AtomicBool>,
    local: SocketAddr,
    thread: Option<JoinHandle<BeaconReport>>,
}

impl BeaconService {
    /// Binds the socket and starts announcing.
    pub fn start(config: BeaconConfig) -> io::Result<Self> {
        if !valid_server_name(&config.name) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "server name must be 1-64 UTF-8 bytes without control characters",
            ));
        }
        if config.control_port == 0 || config.realtime_port == 0 || config.interval.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "beacon needs nonzero ports and interval",
            ));
        }
        let socket = UdpSocket::bind(config.bind)?;
        socket.set_broadcast(true)?;
        socket.set_read_timeout(Some(RECEIVE_TIMEOUT.min(config.interval)))?;
        let local = socket.local_addr()?;
        let stop = Arc::new(AtomicBool::new(false));
        let busy = Arc::new(AtomicBool::new(false));
        let (thread_stop, thread_busy) = (Arc::clone(&stop), Arc::clone(&busy));
        let thread = thread::Builder::new()
            .name("snailxr-beacon".into())
            .spawn(move || run(&socket, &config, &thread_stop, &thread_busy))?;
        Ok(Self {
            stop,
            busy,
            local,
            thread: Some(thread),
        })
    }

    /// Set while a headset session is active; the beacon reports it as busy.
    pub fn busy_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.busy)
    }

    pub const fn local_addr(&self) -> SocketAddr {
        self.local
    }

    /// Stops the thread and returns its counters.
    pub fn shutdown(mut self) -> BeaconReport {
        self.stop_and_join()
    }

    fn stop_and_join(&mut self) -> BeaconReport {
        self.stop.store(true, Ordering::Release);
        self.thread
            .take()
            .and_then(|thread| thread.join().ok())
            .unwrap_or_default()
    }
}

impl Drop for BeaconService {
    fn drop(&mut self) {
        self.stop_and_join();
    }
}

fn run(
    socket: &UdpSocket,
    config: &BeaconConfig,
    stop: &AtomicBool,
    busy: &AtomicBool,
) -> BeaconReport {
    let mut report = BeaconReport::default();
    let mut beacon = [0; MAX_DISCOVERY_DATAGRAM_BYTES];
    let mut input = [0; MAX_DISCOVERY_DATAGRAM_BYTES];
    let mut next_broadcast = Instant::now();
    let mut budget = ReplyBudget::default();
    while !stop.load(Ordering::Acquire) {
        let now = Instant::now();
        if now >= next_broadcast {
            next_broadcast = now + config.interval;
            let length = encode_beacon(config, busy.load(Ordering::Acquire), &mut beacon);
            for target in &config.broadcast {
                count_send(&mut report, socket.send_to(&beacon[..length], target));
            }
        }
        let (received, peer) = match socket.recv_from(&mut input) {
            Ok(datagram) => datagram,
            // Timeouts, and ICMP errors Linux reports on the next receive.
            Err(_) => continue,
        };
        match decode_discovery(&input[..received]) {
            Ok(DiscoveryPacket::Probe(_)) => {
                if budget.take(Instant::now()) {
                    let length = encode_beacon(config, busy.load(Ordering::Acquire), &mut beacon);
                    if count_send(&mut report, socket.send_to(&beacon[..length], peer)) {
                        report.probes_answered += 1;
                    }
                } else {
                    report.probes_rate_limited += 1;
                }
            }
            Ok(DiscoveryPacket::Beacon(_)) | Err(_) => report.ignored_datagrams += 1,
        }
    }
    report
}

fn encode_beacon(config: &BeaconConfig, busy: bool, out: &mut [u8]) -> usize {
    let packet = DiscoveryPacket::Beacon(ServerBeacon {
        window: ProtocolWindow::current(),
        server_id: config.server_id,
        control_port: config.control_port,
        realtime_port: config.realtime_port,
        busy,
        name: &config.name,
    });
    // `start` validated every field and the buffer has the maximum size.
    encode_discovery(&packet, out).unwrap_or(0)
}

fn count_send(report: &mut BeaconReport, result: io::Result<usize>) -> bool {
    if result.is_ok() {
        report.beacons_sent += 1;
    } else {
        report.send_failures += 1;
    }
    result.is_ok()
}

/// Fixed one-second window of probe replies.
#[derive(Default)]
struct ReplyBudget {
    window_start: Option<Instant>,
    used: u32,
}

impl ReplyBudget {
    fn take(&mut self, now: Instant) -> bool {
        let fresh = self
            .window_start
            .is_none_or(|start| now.duration_since(start) >= Duration::from_secs(1));
        if fresh {
            self.window_start = Some(now);
            self.used = 0;
        }
        if self.used >= MAX_PROBE_REPLIES_PER_SECOND {
            return false;
        }
        self.used += 1;
        true
    }
}

/// The name announced by default: the kernel host name, cut to 64 bytes, or
/// [`FALLBACK_SERVER_NAME`].
pub fn default_server_name() -> String {
    fs::read_to_string("/proc/sys/kernel/hostname")
        .ok()
        .map(|name| truncate_server_name(&name).to_owned())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| FALLBACK_SERVER_NAME.to_owned())
}

/// `<config dir>/snailxr/server_id`, next to `server.conf`.
pub fn default_server_id_path() -> Option<PathBuf> {
    crate::control::default_server_conf_path().map(|conf| conf.with_file_name("server_id"))
}

/// Reads this installation's 16-byte identity (32 hex digits), creating it
/// from `/dev/urandom` the first time. A damaged file is an error, never
/// silently replaced: pairing (UX-12) binds secrets to this identity.
pub fn load_or_create_server_id(path: &Path) -> io::Result<[u8; 16]> {
    match fs::read_to_string(path) {
        Ok(text) => parse_server_id(text.trim()).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("{} is not 32 hex digits", path.display()),
            )
        }),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let mut id = [0; 16];
            while id == [0; 16] {
                fs::File::open("/dev/urandom")?.read_exact(&mut id)?;
            }
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent)?;
            }
            let temporary = path.with_extension("tmp");
            {
                let mut file = fs::File::create(&temporary)?;
                writeln!(file, "{}", format_server_id(&id))?;
                file.sync_all()?;
            }
            fs::rename(&temporary, path)?;
            Ok(id)
        }
        Err(error) => Err(error),
    }
}

/// Lowercase hex, 32 digits.
pub fn format_server_id(id: &[u8; 16]) -> String {
    id.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn parse_server_id(text: &str) -> Option<[u8; 16]> {
    if text.len() != 32 || !text.is_ascii() {
        return None;
    }
    let mut id = [0; 16];
    for (index, byte) in id.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&text[index * 2..index * 2 + 2], 16).ok()?;
    }
    (id != [0; 16]).then_some(id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use snail_protocol::{DiscoveryProbe, ProtocolWindow};

    fn loopback_config(name: &str, broadcast: Vec<SocketAddr>) -> BeaconConfig {
        BeaconConfig {
            bind: "127.0.0.1:0".parse().unwrap(),
            broadcast,
            interval: Duration::from_millis(50),
            name: name.to_owned(),
            server_id: [7; 16],
            control_port: 39_451,
            realtime_port: 39_452,
        }
    }

    fn receive_beacon(socket: &UdpSocket) -> (bool, String, SocketAddr) {
        let mut buffer = [0; MAX_DISCOVERY_DATAGRAM_BYTES];
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            let Ok((length, from)) = socket.recv_from(&mut buffer) else {
                continue;
            };
            if let Ok(DiscoveryPacket::Beacon(beacon)) = decode_discovery(&buffer[..length]) {
                assert_eq!(beacon.server_id, [7; 16]);
                assert_eq!(beacon.window, ProtocolWindow::current());
                assert_eq!(
                    (beacon.control_port, beacon.realtime_port),
                    (39_451, 39_452)
                );
                return (beacon.busy, beacon.name.to_owned(), from);
            }
        }
        panic!("no beacon within 5 s");
    }

    #[test]
    fn periodic_beacon_reports_the_busy_flag() {
        let listener = UdpSocket::bind("127.0.0.1:0").unwrap();
        listener
            .set_read_timeout(Some(Duration::from_millis(200)))
            .unwrap();
        let service = BeaconService::start(loopback_config(
            "desk-pc",
            vec![listener.local_addr().unwrap()],
        ))
        .unwrap();
        let (busy, name, from) = receive_beacon(&listener);
        assert!(!busy);
        assert_eq!(name, "desk-pc");
        assert_eq!(from, service.local_addr());

        service.busy_flag().store(true, Ordering::Release);
        let deadline = Instant::now() + Duration::from_secs(5);
        while !receive_beacon(&listener).0 {
            assert!(Instant::now() < deadline, "busy never announced");
        }
        let report = service.shutdown();
        assert!(report.beacons_sent >= 2);
        assert_eq!(report.send_failures, 0);
    }

    #[test]
    fn probes_get_a_unicast_reply_within_the_budget() {
        // No broadcast target: every beacon seen here answers a probe.
        let service = BeaconService::start(loopback_config("pc", Vec::new())).unwrap();
        let headset = UdpSocket::bind("127.0.0.1:0").unwrap();
        headset
            .set_read_timeout(Some(Duration::from_millis(200)))
            .unwrap();
        let mut probe = [0; MAX_DISCOVERY_DATAGRAM_BYTES];
        let length = encode_discovery(
            &DiscoveryPacket::Probe(DiscoveryProbe {
                window: ProtocolWindow::current(),
            }),
            &mut probe,
        )
        .unwrap();
        headset
            .send_to(&probe[..length], service.local_addr())
            .unwrap();
        let (_, name, _) = receive_beacon(&headset);
        assert_eq!(name, "pc");

        // Garbage and other beacons are ignored, never answered.
        headset
            .send_to(b"not discovery", service.local_addr())
            .unwrap();
        // A burst over the budget is cut, not amplified.
        for _ in 0..MAX_PROBE_REPLIES_PER_SECOND * 2 {
            headset
                .send_to(&probe[..length], service.local_addr())
                .unwrap();
        }
        thread::sleep(Duration::from_millis(300));
        let report = service.shutdown();
        assert_eq!(report.ignored_datagrams, 1);
        assert!(report.probes_answered <= u64::from(MAX_PROBE_REPLIES_PER_SECOND) * 2);
        assert!(report.probes_rate_limited > 0);
        assert_eq!(
            report.probes_answered + report.probes_rate_limited,
            u64::from(MAX_PROBE_REPLIES_PER_SECOND) * 2 + 1
        );
    }

    #[test]
    fn invalid_names_are_refused_at_start() {
        for name in ["", "a\nb", &"x".repeat(65)] {
            assert!(BeaconService::start(loopback_config(name, Vec::new())).is_err());
        }
    }

    #[test]
    fn reply_budget_refills_every_second() {
        let mut budget = ReplyBudget::default();
        let start = Instant::now();
        for _ in 0..MAX_PROBE_REPLIES_PER_SECOND {
            assert!(budget.take(start));
        }
        assert!(!budget.take(start + Duration::from_millis(999)));
        assert!(budget.take(start + Duration::from_secs(1)));
    }

    #[test]
    fn server_id_is_created_once_and_kept() {
        let directory =
            std::env::temp_dir().join(format!("snailxr-server-id-{}", std::process::id()));
        let _ = fs::remove_dir_all(&directory);
        let path = directory.join("nested").join("server_id");
        let first = load_or_create_server_id(&path).unwrap();
        assert_ne!(first, [0; 16]);
        assert_eq!(load_or_create_server_id(&path).unwrap(), first);
        assert_eq!(
            fs::read_to_string(&path).unwrap().trim(),
            format_server_id(&first)
        );

        fs::write(&path, "not hex\n").unwrap();
        assert_eq!(
            load_or_create_server_id(&path).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        fs::write(&path, format!("{}\n", "0".repeat(32))).unwrap();
        assert!(load_or_create_server_id(&path).is_err());
        fs::remove_dir_all(&directory).unwrap();
    }

    #[test]
    fn default_name_is_usable() {
        assert!(valid_server_name(&default_server_name()));
    }
}
