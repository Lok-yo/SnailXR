//! Explicit calibration control plus raw newest-only M6 publication.
use snail_local_ipc::{
    calibration::{
        serve_calibration_connection, BoundTracking, CalibrationListener, CalibrationMailbox,
        ChannelError,
    },
    ServerEpoch,
};
use snail_runtime::{
    CalibrationPolicy, RuntimeTracking, SourceSpaceBinding, TrackingSink, TrackingSubmit,
};
use std::io;
use std::path::Path;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};
use std::thread::{self, JoinHandle};
use std::time::Duration;

const IO_TIMEOUT: Duration = Duration::from_millis(100);

#[derive(Clone, Copy, Debug, Default)]
pub struct CalibrationServiceReport {
    pub connections: u64,
    /// Requests in cleanly completed connections, not all received requests.
    pub completed_connection_requests: u64,
    pub connection_errors: u64,
}

/// Socket I/O has its own single-consumer worker, never the Quest receive loop.
pub struct CalibrationIpcService {
    mailbox: Arc<CalibrationMailbox>,
    stop: Arc<AtomicBool>,
    report: Arc<Mutex<CalibrationServiceReport>>,
    thread: Option<JoinHandle<io::Result<()>>>,
}
impl CalibrationIpcService {
    pub fn bind(path: impl AsRef<Path>) -> io::Result<Self> {
        let epoch = ServerEpoch::generate()?;
        let mailbox = Arc::new(
            CalibrationMailbox::new(epoch, CalibrationPolicy::default())
                .map_err(io::Error::other)?,
        );
        let listener = CalibrationListener::bind(path)?;
        let stop = Arc::new(AtomicBool::new(false));
        let report = Arc::new(Mutex::new(CalibrationServiceReport::default()));
        let (worker_mailbox, worker_stop, worker_report) =
            (mailbox.clone(), stop.clone(), report.clone());
        let thread = thread::Builder::new()
            .name("snailxr-calibration-service".into())
            .spawn(move || {
                while !worker_stop.load(Ordering::Acquire) {
                    match listener.accept() {
                        Ok(stream) => {
                            if let Ok(mut report) = worker_report.lock() {
                                report.connections = report.connections.saturating_add(1);
                            }
                            let result = serve_calibration_connection(
                                stream,
                                &worker_mailbox,
                                &worker_stop,
                                IO_TIMEOUT,
                            );
                            if let Ok(mut report) = worker_report.lock() {
                                match result {
                                    Ok(requests) => {
                                        report.completed_connection_requests = report
                                            .completed_connection_requests
                                            .saturating_add(requests)
                                    }
                                    Err(_) if worker_stop.load(Ordering::Acquire) => {}
                                    Err(_) => {
                                        report.connection_errors =
                                            report.connection_errors.saturating_add(1)
                                    }
                                }
                            }
                        }
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                            thread::park_timeout(Duration::from_millis(1))
                        }
                        Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                        Err(e) => return Err(e),
                    }
                }
                Ok(())
            })?;
        Ok(Self {
            mailbox,
            stop,
            report,
            thread: Some(thread),
        })
    }
    pub fn mailbox(&self) -> Arc<CalibrationMailbox> {
        self.mailbox.clone()
    }
    pub fn epoch(&self) -> ServerEpoch {
        self.mailbox.epoch()
    }
    pub fn shutdown(mut self) -> io::Result<CalibrationServiceReport> {
        self.stop_worker()?;
        self.report
            .lock()
            .map(|report| *report)
            .map_err(|_| io::Error::other("calibration report poisoned"))
    }
    fn stop_worker(&mut self) -> io::Result<()> {
        self.mailbox.invalidate();
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            thread.thread().unpark();
            thread
                .join()
                .map_err(|_| io::Error::other("calibration service panicked"))??;
        }
        Ok(())
    }
}
impl Drop for CalibrationIpcService {
    fn drop(&mut self) {
        let _ = self.stop_worker();
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct CalibrationTrackingReport {
    pub published: u64,
    pub busy: u64,
    pub rejected: u64,
    pub clears: u64,
}
pub struct CalibrationTrackingSink {
    mailbox: Arc<CalibrationMailbox>,
    source_space_id: u64,
    report: CalibrationTrackingReport,
}
impl CalibrationTrackingSink {
    pub fn new(mailbox: Arc<CalibrationMailbox>, source_space_id: u64) -> io::Result<Self> {
        if source_space_id == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "source space must be declared",
            ));
        }
        Ok(Self {
            mailbox,
            source_space_id,
            report: CalibrationTrackingReport::default(),
        })
    }
    pub fn report(&self) -> CalibrationTrackingReport {
        self.report
    }
}
impl TrackingSink for CalibrationTrackingSink {
    fn try_submit_tracking(&mut self, tracking: RuntimeTracking) -> TrackingSubmit {
        let source = SourceSpaceBinding {
            publisher_epoch: u128::from_le_bytes(self.mailbox.epoch().as_bytes()),
            session_id: tracking.session_id,
            space_id: self.source_space_id,
            generation: tracking.reference_space_generation(),
        };
        match self.mailbox.try_publish(BoundTracking { source, tracking }) {
            Ok(()) => {
                self.report.published = self.report.published.saturating_add(1);
                TrackingSubmit::Accepted
            }
            Err(ChannelError::Busy) => {
                self.report.busy = self.report.busy.saturating_add(1);
                TrackingSubmit::Busy
            }
            Err(_) => {
                self.mailbox.invalidate();
                self.report.rejected = self.report.rejected.saturating_add(1);
                TrackingSubmit::Unavailable
            }
        }
    }
    fn clear_tracking(&mut self) {
        self.mailbox.invalidate();
        self.report.clears = self.report.clears.saturating_add(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use snail_core::{
        ClockDomain, DurationNs, Pose, PoseComponentState, PoseSample, PoseValidity,
        ReferenceSpaceGeneration, SessionId, TimestampNs, TrackingSnapshot,
    };
    use snail_local_ipc::calibration::{CalibrationClient, CalibrationRequest};
    use snail_runtime::AppSpaceBinding;
    use std::os::unix::fs::DirBuilderExt;
    use std::time::Instant;
    fn raw() -> RuntimeTracking {
        let pc = TimestampNs::new(ClockDomain::Pc, 1_000);
        let h = TimestampNs::new(ClockDomain::Headset, 500);
        RuntimeTracking {
            session_id: SessionId::new(42),
            sequence: 1,
            source: TrackingSnapshot {
                observed_time: h,
                pose_time: h,
                target_display_time: h,
                reference_space_generation: ReferenceSpaceGeneration::INITIAL,
                head: PoseSample {
                    pose: Pose::IDENTITY,
                    predicted: false,
                    validity: PoseValidity {
                        position: PoseComponentState::Tracked,
                        orientation: PoseComponentState::Tracked,
                        linear_velocity_valid: false,
                        angular_velocity_valid: false,
                    },
                },
                controllers: [None; 2],
            },
            received_at_pc: pc,
            observed_at_pc: pc,
            pose_time_pc: pc,
            target_display_time_pc: pc,
            mapping_revision: 1,
            mapping_uncertainty: DurationNs::ZERO,
        }
    }
    fn request() -> CalibrationRequest {
        CalibrationRequest {
            target: AppSpaceBinding {
                epoch: 2,
                space_id: 3,
                generation: ReferenceSpaceGeneration::INITIAL,
            },
            consumed_spatial_revision: 0,
        }
    }
    #[test]
    fn m6_sink_preserves_raw_source_and_clear_or_session_replacement_cannot_offer_alignment() {
        let mailbox = Arc::new(
            CalibrationMailbox::new(ServerEpoch::from_u128(1), CalibrationPolicy::default())
                .unwrap(),
        );
        assert!(CalibrationTrackingSink::new(mailbox.clone(), 0).is_err());
        let mut sink = CalibrationTrackingSink::new(mailbox.clone(), 9).unwrap();
        let first = raw();
        assert_eq!(sink.try_submit_tracking(first), TrackingSubmit::Accepted);
        let reply = mailbox.try_reply(request()).unwrap();
        let published = reply.latest.unwrap();
        assert_eq!(published.tracking, first);
        assert_eq!(published.source.publisher_epoch, 1);
        assert_eq!(published.source.space_id, 9);
        assert!(reply.offer.is_none());
        let mut changed = first;
        changed.session_id = SessionId::new(43);
        assert_eq!(sink.try_submit_tracking(changed), TrackingSubmit::Accepted);
        let reply = mailbox.try_reply(request()).unwrap();
        assert_eq!(reply.latest.unwrap().tracking, changed);
        assert!(reply.offer.is_none());
        sink.clear_tracking();
        assert!(mailbox.try_reply(request()).unwrap().latest.is_none());
        assert_eq!(sink.report().clears, 1);
    }
    #[test]
    fn service_shutdown_is_bounded_with_an_idle_connected_peer_and_removes_its_socket() {
        let suffix = u128::from_le_bytes(ServerEpoch::generate().unwrap().as_bytes());
        let directory =
            std::env::temp_dir().join(format!("sx-cal-service-{}-{suffix:x}", std::process::id()));
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&directory)
            .unwrap();
        let socket = directory.join("cal.sock");
        let service = CalibrationIpcService::bind(&socket).unwrap();
        let mut client =
            CalibrationClient::connect_timeout(&socket, Duration::from_millis(100)).unwrap();
        client.poll(request(), Duration::from_millis(100)).unwrap();
        let started = Instant::now();
        let report = service.shutdown().unwrap();
        assert!(started.elapsed() < Duration::from_secs(1));
        assert_eq!(report.connections, 1);
        assert!(!socket.exists());
        drop(client);
        std::fs::remove_dir(directory).unwrap();
    }
}
