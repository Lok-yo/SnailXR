//! One background IPC reader and one inline newest-pose slot per layer instance.

use std::io;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, TryLockError};
use std::thread::{self, JoinHandle};

use snail_local_ipc::{
    PoseClient, PoseCursor, PoseReplyState, PoseUpdate, ServerEpoch, SystemMonotonicClock,
};

use crate::config::WorkerConfig;

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct CachedPose {
    pub epoch: ServerEpoch,
    pub update: PoseUpdate,
    pub received_at_worker_ns: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ReadError {
    Busy,
    Unavailable,
}

#[derive(Default)]
struct Mailbox {
    value: Mutex<Option<CachedPose>>,
    stop: AtomicBool,
    requests: AtomicU64,
    replies: AtomicU64,
    reconnects: AtomicU64,
    io_errors: AtomicU64,
    rejects: AtomicU64,
    replaced: AtomicU64,
    identity_changes: AtomicU64,
}

impl Mailbox {
    fn replace(&self, pose: Option<CachedPose>) {
        // Only the background worker writes. Blocking here never blocks a
        // callback, whose reader uses try_lock and immediately falls back.
        if let Ok(mut value) = self.value.lock() {
            if value.is_some() && pose.is_some() {
                self.replaced.fetch_add(1, Ordering::Relaxed);
            }
            *value = pose;
        }
    }
}

pub(crate) struct PoseWorker {
    mailbox: Arc<Mailbox>,
    thread: Option<JoinHandle<()>>,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct WorkerReport {
    pub requests: u64,
    pub replies: u64,
    pub reconnects: u64,
    pub io_errors: u64,
    pub rejects: u64,
    pub replaced: u64,
    pub identity_changes: u64,
}

impl PoseWorker {
    pub fn stop(&mut self) {
        self.mailbox.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            thread.thread().unpark();
            // Instance teardown only; socket operations have finite deadlines.
            let _ = thread.join();
        }
    }

    pub fn start(config: WorkerConfig) -> io::Result<Self> {
        let mailbox = Arc::new(Mailbox::default());
        let worker_mailbox = Arc::clone(&mailbox);
        let thread = thread::Builder::new()
            .name("snailxr-pose-ipc".into())
            .spawn(move || run(config, &worker_mailbox))?;
        Ok(Self {
            mailbox,
            thread: Some(thread),
        })
    }

    pub fn try_snapshot(&self) -> Result<CachedPose, ReadError> {
        if self.mailbox.stop.load(Ordering::Acquire) {
            return Err(ReadError::Unavailable);
        }
        match self.mailbox.value.try_lock() {
            Ok(value) => value.ok_or(ReadError::Unavailable),
            Err(TryLockError::WouldBlock) => Err(ReadError::Busy),
            Err(TryLockError::Poisoned(_)) => Err(ReadError::Unavailable),
        }
    }

    pub fn report(&self) -> WorkerReport {
        let m = &self.mailbox;
        WorkerReport {
            requests: m.requests.load(Ordering::Relaxed),
            replies: m.replies.load(Ordering::Relaxed),
            reconnects: m.reconnects.load(Ordering::Relaxed),
            io_errors: m.io_errors.load(Ordering::Relaxed),
            rejects: m.rejects.load(Ordering::Relaxed),
            replaced: m.replaced.load(Ordering::Relaxed),
            identity_changes: m.identity_changes.load(Ordering::Relaxed),
        }
    }
}

impl Drop for PoseWorker {
    fn drop(&mut self) {
        self.stop();
    }
}

impl std::fmt::Display for WorkerReport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "requests={} replies={} reconnects={} io_errors={} rejects={} replaced={} identity_changes={}", self.requests, self.replies, self.reconnects, self.io_errors, self.rejects, self.replaced, self.identity_changes)
    }
}

fn run(config: WorkerConfig, mailbox: &Mailbox) {
    let clock = SystemMonotonicClock;
    while !mailbox.stop.load(Ordering::Acquire) {
        let connection =
            PoseClient::connect_timeout(&config.socket, config.io_timeout).and_then(|client| {
                client.set_read_timeout(Some(config.io_timeout))?;
                client.set_write_timeout(Some(config.io_timeout))?;
                Ok(client)
            });
        let Ok(mut client) = connection else {
            mailbox.io_errors.fetch_add(1, Ordering::Relaxed);
            mailbox.replace(None);
            thread::park_timeout(config.reconnect_interval);
            continue;
        };
        mailbox.reconnects.fetch_add(1, Ordering::Relaxed);
        let mut cursor = PoseCursor::EMPTY;
        let mut previous: Option<CachedPose> = None;
        while !mailbox.stop.load(Ordering::Acquire) {
            mailbox.requests.fetch_add(1, Ordering::Relaxed);
            let Ok(reply) = client.request_latest_timeout(cursor, config.io_timeout) else {
                mailbox.io_errors.fetch_add(1, Ordering::Relaxed);
                break;
            };
            mailbox.replies.fetch_add(1, Ordering::Relaxed);
            let Ok(now) = clock.now() else {
                break;
            };
            let pose = match reply.state {
                PoseReplyState::Updated(update) | PoseReplyState::Unchanged(update) => {
                    let next = CachedPose {
                        epoch: reply.server_epoch,
                        update,
                        received_at_worker_ns: now.as_nanos(),
                    };
                    let unchanged = matches!(reply.state, PoseReplyState::Unchanged(_));
                    if !admissible_reply(previous, next, unchanged) {
                        mailbox.rejects.fetch_add(1, Ordering::Relaxed);
                        break;
                    }
                    if previous.is_some_and(|old| !same_identity(old, next)) {
                        mailbox.replace(None);
                        mailbox.identity_changes.fetch_add(1, Ordering::Relaxed);
                    }
                    Some(next)
                }
                PoseReplyState::NoSample
                | PoseReplyState::Invalidated(_)
                | PoseReplyState::Busy => None,
            };
            mailbox.replace(pose);
            previous = pose;
            cursor = cursor.after(reply);
            thread::park_timeout(config.poll_interval);
        }
        // A timeout or malformed reply closes this stream. Partial bytes are
        // never retried on the same stream and old poses cannot survive it.
        mailbox.replace(None);
        thread::park_timeout(config.reconnect_interval);
    }
    mailbox.replace(None);
}

fn same_identity(old: CachedPose, next: CachedPose) -> bool {
    old.epoch == next.epoch
        && old.update.session_id == next.update.session_id
        && old.update.source == next.update.source
        && old.update.source_space_id == next.update.source_space_id
        && old.update.reference_space_generation == next.update.reference_space_generation
        && old.update.clock_mapping_revision == next.update.clock_mapping_revision
        && old.update.spatial_transform_revision == next.update.spatial_transform_revision
}

fn admissible_reply(previous: Option<CachedPose>, next: CachedPose, unchanged: bool) -> bool {
    if next.epoch.is_empty() || !next.update.is_well_formed() {
        return false;
    }
    let Some(old) = previous else {
        return !unchanged;
    };
    if unchanged {
        return old.epoch == next.epoch && old.update == next.update;
    }
    if !same_identity(old, next) {
        return true;
    }
    let delta = next.update.sequence.wrapping_sub(old.update.sequence);
    (delta > 0 && delta < (1 << 31) && next.update.observed_at_pc >= old.update.observed_at_pc)
        || (delta == 0 && old.update == next.update)
}

#[cfg(test)]
mod tests {
    use super::{Mailbox, ReadError};
    #[test]
    fn frame_reader_never_waits_for_the_worker() {
        let mailbox = std::sync::Arc::new(Mailbox::default());
        let worker = super::PoseWorker {
            mailbox: mailbox.clone(),
            thread: None,
        };
        let guard = mailbox.value.lock().unwrap();
        assert_eq!(worker.try_snapshot(), Err(ReadError::Busy));
        drop(guard);
        assert_eq!(worker.try_snapshot(), Err(ReadError::Unavailable));
    }

    #[test]
    fn replies_reject_reordering_and_false_unchanged_but_allow_wrap_and_new_epochs() {
        let old = crate::test_support::cached(u32::MAX);
        let next = crate::test_support::cached(0);
        assert!(super::admissible_reply(Some(old), next, false));
        assert!(!super::admissible_reply(Some(next), old, false));
        assert!(super::admissible_reply(Some(old), old, true));
        assert!(!super::admissible_reply(Some(old), next, true));
        let mut restarted = old;
        restarted.epoch = snail_local_ipc::ServerEpoch::from_u128(2);
        restarted.update.sequence = 1;
        assert!(super::admissible_reply(Some(old), restarted, false));
        assert!(!super::admissible_reply(Some(old), restarted, true));
        assert!(!super::admissible_reply(None, next, true));
    }
}
