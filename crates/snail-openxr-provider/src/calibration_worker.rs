//! Explicit own-provider consumer; no socket operation runs in an XR callback.
use super::{
    app_space_binding, install_calibration, submit_calibrated_tracking, CalibrationRevocation,
    ProviderTrackingError,
};
use openxr_sys::{self as xr, Handle};
use snail_local_ipc::{
    calibration::{CalibrationClient, CalibrationRequest},
    SystemMonotonicClock,
};
use snail_runtime::{CalibrationPolicy, CalibrationRecord};
use std::io;
use std::path::PathBuf;
use std::sync::{
    atomic::{AtomicBool, AtomicU64, Ordering},
    Arc,
};
use std::thread::{self, JoinHandle};
use std::time::Duration;

#[derive(Clone, Debug)]
pub struct CalibrationWorkerConfig {
    pub socket: PathBuf,
    pub io_timeout: Duration,
    pub poll_interval: Duration,
    pub reconnect_interval: Duration,
}
impl CalibrationWorkerConfig {
    pub fn new(socket: impl Into<PathBuf>) -> Self {
        Self {
            socket: socket.into(),
            io_timeout: Duration::from_millis(20),
            poll_interval: Duration::from_millis(2),
            reconnect_interval: Duration::from_millis(20),
        }
    }
    fn validate(&self) -> io::Result<()> {
        if self.socket.as_os_str().is_empty()
            || [self.io_timeout, self.poll_interval, self.reconnect_interval]
                .into_iter()
                .any(|d| d < Duration::from_millis(1) || d > Duration::from_millis(200))
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "worker durations must be 1..200 ms and socket explicit",
            ));
        }
        Ok(())
    }
}
#[derive(Clone, Copy, Debug, Default)]
pub struct CalibrationWorkerReport {
    pub connections: u64,
    pub replies: u64,
    pub io_errors: u64,
    pub installed: u64,
    pub controls_rejected: u64,
    pub samples_accepted: u64,
    pub samples_rejected: u64,
    pub busy: u64,
    pub revocations: u64,
    pub last_mapping_revision: u64,
}
#[derive(Default)]
struct Shared {
    stop: AtomicBool,
    connections: AtomicU64,
    replies: AtomicU64,
    io_errors: AtomicU64,
    installed: AtomicU64,
    controls_rejected: AtomicU64,
    samples_accepted: AtomicU64,
    samples_rejected: AtomicU64,
    busy: AtomicU64,
    revocations: AtomicU64,
    last_mapping_revision: AtomicU64,
}
fn inc(counter: &AtomicU64) {
    let _ = counter.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
        Some(n.saturating_add(1))
    });
}
fn notify(token: &CalibrationRevocation, shared: &Shared) {
    let _ = token.revoke();
    inc(&shared.revocations);
}

/// Start/stop belongs to the session's owning control path, not an XR frame callback.
/// At most one worker claims a native session; old claims cannot affect replacements.
pub struct CalibrationWorker {
    shared: Arc<Shared>,
    revocation: CalibrationRevocation,
    claim: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}
impl CalibrationWorker {
    pub fn start(
        session: xr::Session,
        target: xr::Space,
        config: CalibrationWorkerConfig,
    ) -> io::Result<Self> {
        config.validate()?;
        let (binding, revocation, claim, initial_revision) =
            super::tracking::prepare_remote_input(session, target)
                .map_err(|e| io::Error::other(format!("remote input selection: {e:?}")))?;
        let shared = Arc::new(Shared::default());
        let (worker_shared, worker_revocation, worker_claim) =
            (shared.clone(), revocation.clone(), claim.clone());
        let session_raw = session.into_raw();
        let target_raw = target.into_raw();
        let thread = thread::Builder::new()
            .name("snailxr-calibrated-input".into())
            .spawn(move || {
                struct Release {
                    token: CalibrationRevocation,
                    claim: Arc<AtomicBool>,
                    shared: Arc<Shared>,
                }
                impl Drop for Release {
                    fn drop(&mut self) {
                        notify(&self.token, &self.shared);
                        self.claim.store(false, Ordering::Release);
                    }
                }
                let _release = Release {
                    token: worker_revocation.clone(),
                    claim: worker_claim,
                    shared: worker_shared.clone(),
                };
                let session = xr::Session::from_raw(session_raw);
                let target = xr::Space::from_raw(target_raw);
                let mut consumed = initial_revision;
                while !worker_shared.stop.load(Ordering::Acquire) {
                    // Native ownership must not depend on a publisher answering:
                    // a destroyed target releases this claim even while disconnected.
                    match app_space_binding(session, target) {
                        Ok(current) if current == binding => {}
                        Err(xr::Result::ERROR_RUNTIME_FAILURE) => {
                            inc(&worker_shared.busy);
                            thread::park_timeout(config.poll_interval);
                            continue;
                        }
                        _ => return,
                    }
                    let Ok(mut client) =
                        CalibrationClient::connect_timeout(&config.socket, config.io_timeout)
                    else {
                        inc(&worker_shared.io_errors);
                        thread::park_timeout(config.reconnect_interval);
                        continue;
                    };
                    inc(&worker_shared.connections);
                    let mut last_identity = None;
                    let mut last_source = None;
                    let mut last_attempt = None;
                    loop {
                        if worker_shared.stop.load(Ordering::Acquire) {
                            return;
                        }
                        let reply = match client.poll(
                            CalibrationRequest {
                                target: binding,
                                consumed_spatial_revision: consumed,
                            },
                            config.io_timeout,
                        ) {
                            Ok(reply) => reply,
                            Err(_) => {
                                inc(&worker_shared.io_errors);
                                break;
                            }
                        };
                        inc(&worker_shared.replies);
                        let identity = (reply.publisher_epoch, reply.invalidation_revision);
                        if last_identity.is_some_and(|(epoch, serial)| {
                            epoch == reply.publisher_epoch && reply.invalidation_revision < serial
                        }) {
                            inc(&worker_shared.io_errors);
                            break;
                        }
                        if last_identity != Some(identity) {
                            notify(&worker_revocation, &worker_shared);
                            last_identity = Some(identity);
                            last_source = None;
                            last_attempt = None;
                        }
                        if reply.invalidation_revision == u64::MAX {
                            break;
                        }
                        if !reply.busy {
                            let source = reply.latest.map(|s| s.source);
                            if last_source != source {
                                notify(&worker_revocation, &worker_shared);
                                last_source = source;
                                last_attempt = None;
                            }
                        }
                        // Invalidation above must notify the prebound capability
                        // BEFORE any contended native-state operation can return Busy.
                        match app_space_binding(session, target) {
                            Ok(current) if current == binding => {}
                            Err(xr::Result::ERROR_RUNTIME_FAILURE) => {
                                inc(&worker_shared.busy);
                                thread::park_timeout(config.poll_interval);
                                continue;
                            }
                            _ => return,
                        }
                        if reply.busy {
                            inc(&worker_shared.busy);
                            thread::park_timeout(config.poll_interval);
                            continue;
                        }
                        if let Some(offer) = reply.offer {
                            if offer.spatial_revision <= consumed {
                                break;
                            }
                            let installed = SystemMonotonicClock
                                .now()
                                .map_err(io::Error::other)
                                .and_then(|now| {
                                    CalibrationRecord::solve(
                                        offer.source_anchor.source,
                                        offer.source_anchor.tracking,
                                        offer.target_anchor,
                                        offer.spatial_revision,
                                        now,
                                        CalibrationPolicy::default(),
                                    )
                                    .map_err(io::Error::other)
                                });
                            match installed {
                                Ok(record) => match install_calibration(session, target, record) {
                                    Ok(()) => {
                                        consumed = offer.spatial_revision;
                                        last_attempt = None;
                                        inc(&worker_shared.installed);
                                    }
                                    Err(ProviderTrackingError::Runtime(
                                        xr::Result::ERROR_RUNTIME_FAILURE,
                                    )) => {
                                        inc(&worker_shared.busy);
                                        thread::park_timeout(config.poll_interval);
                                        continue;
                                    }
                                    Err(_) => {
                                        consumed = offer.spatial_revision;
                                        inc(&worker_shared.controls_rejected);
                                    }
                                },
                                Err(_) => {
                                    consumed = offer.spatial_revision;
                                    inc(&worker_shared.controls_rejected);
                                }
                            }
                        }
                        if let Some(sample) = reply.latest {
                            if last_attempt != Some(sample) {
                                match submit_calibrated_tracking(
                                    session,
                                    sample.source,
                                    sample.tracking,
                                ) {
                                    Ok(()) => {
                                        last_attempt = Some(sample);
                                        inc(&worker_shared.samples_accepted);
                                        worker_shared.last_mapping_revision.store(
                                            sample.tracking.mapping_revision,
                                            Ordering::Relaxed,
                                        );
                                    }
                                    Err(ProviderTrackingError::Runtime(
                                        xr::Result::ERROR_RUNTIME_FAILURE,
                                    )) => inc(&worker_shared.busy),
                                    Err(_) => {
                                        last_attempt = Some(sample);
                                        inc(&worker_shared.samples_rejected);
                                    }
                                }
                            }
                        }
                        thread::park_timeout(config.poll_interval);
                    }
                    notify(&worker_revocation, &worker_shared);
                    thread::park_timeout(config.reconnect_interval);
                }
            });
        let thread = match thread {
            Ok(thread) => thread,
            Err(error) => {
                notify(&revocation, &shared);
                claim.store(false, Ordering::Release);
                return Err(error);
            }
        };
        Ok(Self {
            shared,
            revocation,
            claim,
            thread: Some(thread),
        })
    }
    pub fn report(&self) -> CalibrationWorkerReport {
        let s = &self.shared;
        CalibrationWorkerReport {
            connections: s.connections.load(Ordering::Relaxed),
            replies: s.replies.load(Ordering::Relaxed),
            io_errors: s.io_errors.load(Ordering::Relaxed),
            installed: s.installed.load(Ordering::Relaxed),
            controls_rejected: s.controls_rejected.load(Ordering::Relaxed),
            samples_accepted: s.samples_accepted.load(Ordering::Relaxed),
            samples_rejected: s.samples_rejected.load(Ordering::Relaxed),
            busy: s.busy.load(Ordering::Relaxed),
            revocations: s.revocations.load(Ordering::Relaxed),
            last_mapping_revision: s.last_mapping_revision.load(Ordering::Relaxed),
        }
    }
    pub fn is_running(&self) -> bool {
        self.claim.load(Ordering::Acquire)
    }
    pub fn stop(&mut self) {
        self.shared.stop.store(true, Ordering::Release);
        if self.claim.load(Ordering::Acquire) {
            notify(&self.revocation, &self.shared);
        }
        if let Some(thread) = self.thread.take() {
            thread.thread().unpark();
            let _ = thread.join();
        }
        self.claim.store(false, Ordering::Release);
    }
}
impl Drop for CalibrationWorker {
    fn drop(&mut self) {
        self.stop();
    }
}
