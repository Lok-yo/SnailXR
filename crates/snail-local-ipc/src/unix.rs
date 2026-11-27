use std::io;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::slot::SlotSnapshot;
use crate::wire::{read_request, write_reply, PoseReplyState};
use crate::{LatestPoseSlot, PoseReply, ServerEpoch, SlotError};

/// A bound local pose socket. The caller owns socket-path lifecycle and should
/// use a private per-user runtime directory.
pub struct PoseIpcListener {
    listener: UnixListener,
}

impl PoseIpcListener {
    pub fn set_nonblocking(&self, nonblocking: bool) -> io::Result<()> {
        self.listener.set_nonblocking(nonblocking)
    }

    /// Binds a new socket and restricts its filesystem mode to owner-only.
    /// Existing paths are never removed or replaced implicitly.
    pub fn bind(path: impl AsRef<Path>) -> io::Result<Self> {
        let listener = UnixListener::bind(path.as_ref())?;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
        Ok(Self { listener })
    }

    /// Accepts one local client. A client connection should be served by its
    /// own bounded worker, not by the Quest UDP receive loop.
    pub fn accept(&self) -> io::Result<UnixStream> {
        self.listener.accept().map(|(stream, _address)| stream)
    }
}

/// Fixed report for one client connection.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct PoseIpcReport {
    pub requests: u64,
    pub updated: u64,
    pub unchanged: u64,
    pub no_sample: u64,
    pub invalidated: u64,
    pub busy: u64,
}

/// Serves one serialized request/reply connection until its client disconnects.
/// At most one request and one corresponding response are in flight.
pub fn serve_connection(
    stream: UnixStream,
    server_epoch: ServerEpoch,
    slot: &LatestPoseSlot,
) -> io::Result<PoseIpcReport> {
    serve_connection_until(stream, server_epoch, slot, &AtomicBool::new(false))
}

/// Serves one connection with cancellation between requests. The caller must
/// set finite stream read/write timeouts to also bound cancellation during I/O.
pub fn serve_connection_until(
    mut stream: UnixStream,
    server_epoch: ServerEpoch,
    slot: &LatestPoseSlot,
    stop: &AtomicBool,
) -> io::Result<PoseIpcReport> {
    if server_epoch.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "pose IPC server epoch must be nonzero",
        ));
    }
    let mut report = PoseIpcReport::default();
    loop {
        if stop.load(Ordering::Acquire) {
            return Ok(report);
        }
        let request = match read_request(&mut stream) {
            Ok(Some(request)) => request,
            Ok(None) => return Ok(report),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) if stop.load(Ordering::Acquire) => return Ok(report),
            Err(error) => return Err(error),
        };
        report.requests = report.requests.saturating_add(1);

        let (state, counter) = match slot.try_snapshot() {
            Ok(SlotSnapshot::Empty) => (PoseReplyState::NoSample, Counter::NoSample),
            Ok(SlotSnapshot::Invalidated(reason)) => {
                (PoseReplyState::Invalidated(reason), Counter::Invalidated)
            }
            Ok(SlotSnapshot::Sample(update)) => {
                let cursor = request.cursor;
                let unchanged = cursor.server_epoch == server_epoch
                    && cursor.session_id == update.session_id
                    && cursor.sequence == update.sequence
                    && cursor.reference_space_generation == update.reference_space_generation.get()
                    && cursor.pose_time_pc_ns == update.pose_time_pc.as_nanos();
                if unchanged {
                    (PoseReplyState::Unchanged(update), Counter::Unchanged)
                } else {
                    (PoseReplyState::Updated(update), Counter::Updated)
                }
            }
            Err(SlotError::Busy | SlotError::Poisoned) => (PoseReplyState::Busy, Counter::Busy),
            Err(SlotError::InvalidSample) => unreachable!("snapshot does not validate a sample"),
        };
        write_reply(
            &mut stream,
            PoseReply {
                server_epoch,
                state,
            },
        )?;
        counter.increment(&mut report);
    }
}

enum Counter {
    Updated,
    Unchanged,
    NoSample,
    Invalidated,
    Busy,
}

impl Counter {
    fn increment(self, report: &mut PoseIpcReport) {
        let counter = match self {
            Self::Updated => &mut report.updated,
            Self::Unchanged => &mut report.unchanged,
            Self::NoSample => &mut report.no_sample,
            Self::Invalidated => &mut report.invalidated,
            Self::Busy => &mut report.busy,
        };
        *counter = counter.saturating_add(1);
    }
}
