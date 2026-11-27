//! Readable connection state published by the network worker.
//!
//! The worker owns the only writer. Readers (startup log today, the in-headset
//! menu later) check [`ConnectionStatusHandle::revision`] — one atomic load —
//! and lock only when it changed. Updates happen on state transitions, never
//! per packet.

use std::fmt;
use std::io;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use snail_protocol::ProtocolVersion;

use crate::network::NetworkWorkerError;
use crate::settings::ServerEndpoints;

/// Where the client is in the connection lifecycle.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) enum ConnectionPhase {
    /// No PC chosen: the worker waits until the menu picks one.
    Idle,
    /// TCP connect and protocol handshake in progress.
    #[default]
    Connecting,
    /// Waiting before the next attempt; see [`ConnectionStatus::issue`].
    Retrying,
    /// Session open, first clock samples not accepted yet.
    SyncingClock,
    /// Clock synchronized, the PC has not started a stream yet.
    WaitingForStream,
    /// Video stream active.
    Streaming,
    /// Worker stopped (app closing).
    Stopped,
}

/// Why the last attempt or session ended, in user terms.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum ConnectionIssue {
    /// Connection refused: the PC answers but SnailXR is not listening.
    ServerNotRunning,
    /// No answer from the address: wrong IP, PC asleep or another network.
    ServerUnreachable,
    /// TCP connected but the handshake never completed.
    ServerNotResponding,
    /// The server closed the handshake for this protocol; an older one is tried next.
    ServerRejectedVersion { proposed: ProtocolVersion },
    /// Every supported protocol was rejected.
    ServerProtocolUnsupported {
        newest: ProtocolVersion,
        oldest: ProtocolVersion,
    },
    /// The server answered with something this app cannot use.
    IncompatibleServer,
    /// The server stopped answering during a session.
    ConnectionLost,
    /// The server ended the session.
    ServerClosedSession,
    /// Anything else, with the technical reason.
    Other(String),
}

impl ConnectionIssue {
    /// Maps a worker error to what the user can act on.
    pub(crate) fn from_error(error: &NetworkWorkerError) -> Self {
        use snail_transport::TransportError;
        let io_kind = match error {
            NetworkWorkerError::Io(error) => Some(error.kind()),
            NetworkWorkerError::Transport(TransportError::Io(error)) => Some(error.kind()),
            _ => None,
        };
        if let Some(kind) = io_kind {
            match kind {
                io::ErrorKind::ConnectionRefused => return Self::ServerNotRunning,
                io::ErrorKind::TimedOut
                | io::ErrorKind::WouldBlock
                | io::ErrorKind::HostUnreachable
                | io::ErrorKind::NetworkUnreachable
                | io::ErrorKind::AddrNotAvailable => return Self::ServerUnreachable,
                io::ErrorKind::ConnectionReset | io::ErrorKind::ConnectionAborted => {
                    return Self::ConnectionLost
                }
                _ => {}
            }
        }
        match error {
            NetworkWorkerError::HandshakeTimeout => Self::ServerNotResponding,
            NetworkWorkerError::InvalidServerHello
            | NetworkWorkerError::MissingServerTrackingCapability => Self::IncompatibleServer,
            NetworkWorkerError::PeerTimedOut => Self::ConnectionLost,
            NetworkWorkerError::PeerDisconnected
            | NetworkWorkerError::Transport(TransportError::ConnectionClosed) => {
                Self::ServerClosedSession
            }
            other => Self::Other(other.to_string()),
        }
    }
}

impl fmt::Display for ConnectionIssue {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ServerNotRunning => formatter
                .write_str("the PC refused the connection: is snail-server running?"),
            Self::ServerUnreachable => formatter.write_str(
                "the PC did not answer: check its IP and that both devices are on the same network",
            ),
            Self::ServerNotResponding => {
                formatter.write_str("the PC accepted the connection but did not complete the handshake")
            }
            Self::ServerRejectedVersion { proposed } => write!(
                formatter,
                "the PC does not accept protocol {}.{}; trying an older one",
                proposed.major, proposed.minor
            ),
            Self::ServerProtocolUnsupported { newest, oldest } => write!(
                formatter,
                "the PC rejected protocols {}.{} to {}.{}: update SnailXR on the PC or on the headset",
                newest.major, newest.minor, oldest.major, oldest.minor
            ),
            Self::IncompatibleServer => {
                formatter.write_str("the PC answered with an incompatible SnailXR server")
            }
            Self::ConnectionLost => formatter.write_str("lost the connection to the PC"),
            Self::ServerClosedSession => formatter.write_str("the PC closed the session"),
            Self::Other(reason) => formatter.write_str(reason),
        }
    }
}

/// Snapshot of the connection, cheap to clone.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct ConnectionStatus {
    pub phase: ConnectionPhase,
    pub server: Option<SocketAddr>,
    /// 1-based connection attempt number.
    pub attempt: u64,
    /// Protocol version the server selected for the current or last session.
    pub negotiated: Option<ProtocolVersion>,
    /// The session runs on an older protocol than this app's newest one.
    pub compatibility_mode: bool,
    /// Reason of the last failure; cleared when a session is established.
    pub issue: Option<ConnectionIssue>,
}

impl ConnectionStatus {
    /// One English line for logs (the menu translates phases and issues itself).
    pub(crate) fn summary(&self) -> String {
        let server = self
            .server
            .map_or_else(|| "no server".to_owned(), |server| server.to_string());
        let version = self
            .negotiated
            .map(|version| format!(" (protocol {}.{})", version.major, version.minor))
            .unwrap_or_default();
        let compatibility = if self.compatibility_mode {
            " in compatibility mode: update the PC for all features"
        } else {
            ""
        };
        match (&self.phase, &self.issue) {
            (ConnectionPhase::Idle, _) => "Not connected: choose a PC in the menu".to_owned(),
            (ConnectionPhase::Connecting, _) => format!("Connecting to {server}…"),
            (ConnectionPhase::Retrying, Some(issue)) => {
                format!("Cannot connect to {server}: {issue}. Retrying…")
            }
            (ConnectionPhase::Retrying, None) => format!("Retrying {server}…"),
            (ConnectionPhase::SyncingClock, _) => {
                format!("Connected to {server}{version}{compatibility}. Syncing clock…")
            }
            (ConnectionPhase::WaitingForStream, _) => {
                format!("Connected to {server}{version}{compatibility}. Waiting for the PC to start a stream")
            }
            (ConnectionPhase::Streaming, _) => format!("Streaming from {server}{version}"),
            (ConnectionPhase::Stopped, _) => "Stopped".to_owned(),
        }
    }
}

struct Shared {
    revision: AtomicU64,
    state: Mutex<State>,
}

struct State {
    status: ConnectionStatus,
    /// Last line written to the log, to avoid one line per 250 ms retry.
    logged: Option<String>,
}

/// Shared connection state: one writer (the worker), any number of readers.
#[derive(Clone)]
pub(crate) struct ConnectionStatusHandle {
    shared: Arc<Shared>,
}

impl ConnectionStatusHandle {
    pub(crate) fn new(server: Option<SocketAddr>) -> Self {
        Self {
            shared: Arc::new(Shared {
                revision: AtomicU64::new(0),
                state: Mutex::new(State {
                    status: ConnectionStatus {
                        server,
                        ..ConnectionStatus::default()
                    },
                    logged: None,
                }),
            }),
        }
    }

    /// Increments on every change; compare before calling [`Self::snapshot`].
    pub(crate) fn revision(&self) -> u64 {
        self.shared.revision.load(Ordering::Acquire)
    }

    pub(crate) fn snapshot(&self) -> ConnectionStatus {
        self.lock().status.clone()
    }

    /// Applies `update` and logs the summary when its text changed.
    /// Returns whether the status changed.
    pub(crate) fn update(&self, update: impl FnOnce(&mut ConnectionStatus)) -> bool {
        let mut state = self.lock();
        let mut next = state.status.clone();
        update(&mut next);
        if next == state.status {
            return false;
        }
        // Each retry passes through Connecting; only its outcome is news.
        let quiet = next.phase == ConnectionPhase::Connecting && state.logged.is_some();
        if !quiet {
            let line = next.summary();
            if state.logged.as_deref() != Some(line.as_str()) {
                log::info!("SnailXR connection: {line}");
                state.logged = Some(line);
            }
        }
        state.status = next;
        self.shared.revision.fetch_add(1, Ordering::Release);
        true
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.shared
            .state
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }
}

struct TargetShared {
    revision: AtomicU64,
    target: Mutex<Option<ServerEndpoints>>,
}

/// The PC the network worker connects to (UX-9). The menu changes it; the
/// worker checks [`Self::revision`] (one atomic load) every loop turn, ends
/// the current session cleanly when it moved and connects to the new PC.
/// `None` leaves the worker idle.
#[derive(Clone)]
pub(crate) struct ServerTargetHandle {
    shared: Arc<TargetShared>,
}

impl ServerTargetHandle {
    pub(crate) fn new(target: Option<ServerEndpoints>) -> Self {
        Self {
            shared: Arc::new(TargetShared {
                revision: AtomicU64::new(0),
                target: Mutex::new(target.filter(|endpoints| endpoints.is_usable())),
            }),
        }
    }

    /// Increments on every change.
    pub(crate) fn revision(&self) -> u64 {
        self.shared.revision.load(Ordering::Acquire)
    }

    /// Revision and target read together.
    pub(crate) fn get(&self) -> (u64, Option<ServerEndpoints>) {
        let target = self.lock();
        (self.revision(), *target)
    }

    /// Points the worker at `target`. Returns false when nothing changed or
    /// the endpoints cannot be connected to (unspecified IP or port 0).
    pub(crate) fn set(&self, target: Option<ServerEndpoints>) -> bool {
        if target.is_some_and(|endpoints| !endpoints.is_usable()) {
            return false;
        }
        let mut current = self.lock();
        if *current == target {
            return false;
        }
        *current = target;
        self.shared.revision.fetch_add(1, Ordering::Release);
        true
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Option<ServerEndpoints>> {
        self.shared
            .target
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn target_changes_bump_the_revision_once() {
        let first = ServerEndpoints::with_default_ports("192.168.1.20".parse().unwrap());
        let handle = ServerTargetHandle::new(None);
        assert_eq!(handle.get(), (0, None));
        assert!(handle.set(Some(first)));
        assert!(!handle.set(Some(first)), "same target");
        assert_eq!(handle.get(), (1, Some(first)));
        let unspecified = ServerEndpoints::with_default_ports("0.0.0.0".parse().unwrap());
        assert!(!handle.set(Some(unspecified)));
        assert!(handle.set(None));
        assert_eq!(handle.get(), (2, None));
        assert_eq!(ServerTargetHandle::new(Some(unspecified)).get(), (0, None));
    }

    #[test]
    fn errors_map_to_actionable_issues() {
        let refused = NetworkWorkerError::Transport(snail_transport::TransportError::Io(
            io::Error::from(io::ErrorKind::ConnectionRefused),
        ));
        assert_eq!(
            ConnectionIssue::from_error(&refused),
            ConnectionIssue::ServerNotRunning
        );
        let timeout = NetworkWorkerError::Io(io::Error::from(io::ErrorKind::TimedOut));
        assert_eq!(
            ConnectionIssue::from_error(&timeout),
            ConnectionIssue::ServerUnreachable
        );
        assert_eq!(
            ConnectionIssue::from_error(&NetworkWorkerError::HandshakeTimeout),
            ConnectionIssue::ServerNotResponding
        );
        assert_eq!(
            ConnectionIssue::from_error(&NetworkWorkerError::PeerTimedOut),
            ConnectionIssue::ConnectionLost
        );
        assert_eq!(
            ConnectionIssue::from_error(&NetworkWorkerError::InvalidServerHello),
            ConnectionIssue::IncompatibleServer
        );
    }

    #[test]
    fn summaries_explain_the_state() {
        let server: SocketAddr = "192.168.1.20:39451".parse().unwrap();
        let mut status = ConnectionStatus {
            phase: ConnectionPhase::Retrying,
            server: Some(server),
            attempt: 3,
            issue: Some(ConnectionIssue::ServerProtocolUnsupported {
                newest: ProtocolVersion::new(0, 6),
                oldest: ProtocolVersion::new(0, 5),
            }),
            ..ConnectionStatus::default()
        };
        assert_eq!(
            status.summary(),
            "Cannot connect to 192.168.1.20:39451: the PC rejected protocols 0.6 to 0.5: update SnailXR on the PC or on the headset. Retrying…"
        );
        status.phase = ConnectionPhase::WaitingForStream;
        status.issue = None;
        status.negotiated = Some(ProtocolVersion::new(0, 5));
        status.compatibility_mode = true;
        assert!(status
            .summary()
            .contains("(protocol 0.5) in compatibility mode"));
    }

    #[test]
    fn revision_changes_only_when_status_changes() {
        let handle = ConnectionStatusHandle::new(None);
        assert_eq!(handle.revision(), 0);
        assert!(handle.update(|status| status.attempt = 1));
        assert_eq!(handle.revision(), 1);
        assert!(!handle.update(|status| status.attempt = 1));
        assert_eq!(handle.revision(), 1);
        assert_eq!(handle.snapshot().attempt, 1);
    }
}
