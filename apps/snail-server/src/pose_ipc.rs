//! Local pose serving and a nonblocking M6-to-IPC sink at the PC composition root.

use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use snail_core::ReferenceSpaceGeneration;
use snail_local_ipc::{
    serve_connection_until, InvalidationReason, LatestPoseSlot, PoseIpcListener, PoseIpcReport,
    PoseSource, PoseUpdate, ServerEpoch, SlotError,
};
use snail_runtime::{RuntimeTracking, TrackingSink, TrackingSubmit};

use crate::socket_guard::{validate_private_socket_parent, OwnedSocketPath};

const IO_TIMEOUT: Duration = Duration::from_millis(100);

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct PoseServiceReport {
    pub connections: u64,
    pub connection_errors: u64,
    pub requests: u64,
    pub updated: u64,
    pub unchanged: u64,
    pub no_sample: u64,
    pub invalidated: u64,
    pub busy: u64,
}

impl PoseServiceReport {
    pub(crate) fn include(&mut self, report: PoseIpcReport) {
        for (total, value) in [
            (&mut self.requests, report.requests),
            (&mut self.updated, report.updated),
            (&mut self.unchanged, report.unchanged),
            (&mut self.no_sample, report.no_sample),
            (&mut self.invalidated, report.invalidated),
            (&mut self.busy, report.busy),
        ] {
            *total = total.saturating_add(value);
        }
    }
}

/// One service thread serves one game connection at a time. Networking is on
/// the M6 thread; this thread only copies its newest pose before writing IPC.
pub struct PoseIpcService {
    slot: Arc<LatestPoseSlot>,
    stop: Arc<AtomicBool>,
    report: Arc<Mutex<PoseServiceReport>>,
    thread: Option<JoinHandle<io::Result<()>>>,
    epoch: ServerEpoch,
    _socket: OwnedSocketPath,
}

impl PoseIpcService {
    /// Requires an existing private directory. Existing socket paths are never
    /// removed to make binding succeed; successful bind owns only its own inode.
    pub fn bind(path: impl AsRef<Path>) -> io::Result<Self> {
        let path = path.as_ref();
        validate_private_socket_parent(path, "pose socket")?;
        let epoch = ServerEpoch::generate()?;
        let listener = PoseIpcListener::bind(path)?;
        let owned_socket = OwnedSocketPath::from_bound(path)?;
        listener.set_nonblocking(true)?;
        let slot = Arc::new(LatestPoseSlot::default());
        let stop = Arc::new(AtomicBool::new(false));
        let report = Arc::new(Mutex::new(PoseServiceReport::default()));
        let (worker_slot, worker_stop, worker_report) =
            (slot.clone(), stop.clone(), report.clone());
        let thread = thread::Builder::new()
            .name("snailxr-pose-service".into())
            .spawn(move || {
                while !worker_stop.load(Ordering::Acquire) {
                    match listener.accept() {
                        Ok(stream) => {
                            stream.set_read_timeout(Some(IO_TIMEOUT))?;
                            stream.set_write_timeout(Some(IO_TIMEOUT))?;
                            if let Ok(mut report) = worker_report.lock() {
                                report.connections = report.connections.saturating_add(1);
                            }
                            let result =
                                serve_connection_until(stream, epoch, &worker_slot, &worker_stop);
                            if let Ok(mut report) = worker_report.lock() {
                                match result {
                                    Ok(connection) => report.include(connection),
                                    Err(_) => {
                                        report.connection_errors =
                                            report.connection_errors.saturating_add(1)
                                    }
                                }
                            }
                        }
                        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                            thread::park_timeout(Duration::from_millis(1))
                        }
                        Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                        Err(error) => return Err(error),
                    }
                }
                Ok(())
            })?;
        Ok(Self {
            slot,
            stop,
            report,
            thread: Some(thread),
            epoch,
            _socket: owned_socket,
        })
    }

    pub fn slot(&self) -> Arc<LatestPoseSlot> {
        self.slot.clone()
    }
    pub fn epoch(&self) -> ServerEpoch {
        self.epoch
    }

    pub fn shutdown(mut self) -> io::Result<PoseServiceReport> {
        self.stop_worker()?;
        self.report
            .lock()
            .map(|report| *report)
            .map_err(|_| io::Error::other("pose service report is poisoned"))
    }

    fn stop_worker(&mut self) -> io::Result<()> {
        self.slot.invalidate(InvalidationReason::ServerStopping);
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            thread.thread().unpark();
            thread
                .join()
                .map_err(|_| io::Error::other("pose service thread panicked"))??;
        }
        Ok(())
    }
}

impl Drop for PoseIpcService {
    fn drop(&mut self) {
        let _ = self.stop_worker();
    }
}

/// Explicit source/calibration metadata supplied by the caller. The source
/// pose remains Quest LOCAL; this struct does not compute spatial calibration.
#[derive(Clone, Copy, Debug)]
pub struct PoseSourceBinding {
    pub source_space_id: u64,
    pub generation: ReferenceSpaceGeneration,
    pub spatial_transform_revision: u64,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct IpcTrackingReport {
    pub published: u64,
    pub busy: u64,
    pub rejected: u64,
    pub clears: u64,
}

pub struct IpcTrackingSink {
    slot: Arc<LatestPoseSlot>,
    binding: PoseSourceBinding,
    report: IpcTrackingReport,
}

impl IpcTrackingSink {
    pub fn new(slot: Arc<LatestPoseSlot>, binding: PoseSourceBinding) -> io::Result<Self> {
        if binding.source_space_id == 0 || binding.spatial_transform_revision == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "source space/revision must be explicitly nonzero",
            ));
        }
        Ok(Self {
            slot,
            binding,
            report: IpcTrackingReport::default(),
        })
    }
    pub fn report(&self) -> IpcTrackingReport {
        self.report
    }
}

impl TrackingSink for IpcTrackingSink {
    fn try_submit_tracking(&mut self, tracking: RuntimeTracking) -> TrackingSubmit {
        if !tracking.is_well_formed()
            || tracking.reference_space_generation() != self.binding.generation
        {
            self.slot
                .invalidate(InvalidationReason::ReferenceSpaceChanged);
            self.report.rejected = self.report.rejected.saturating_add(1);
            return TrackingSubmit::Unavailable;
        }
        let update = PoseUpdate {
            source: PoseSource::QuestM6,
            source_space_id: self.binding.source_space_id,
            session_id: tracking.session_id,
            sequence: tracking.sequence,
            reference_space_generation: tracking.reference_space_generation(),
            clock_mapping_revision: tracking.mapping_revision,
            spatial_transform_revision: self.binding.spatial_transform_revision,
            observed_at_headset: tracking.source.observed_time,
            pose_time_headset: tracking.source.pose_time,
            target_display_time_headset: tracking.source.target_display_time,
            received_at_pc: tracking.received_at_pc,
            observed_at_pc: tracking.observed_at_pc,
            pose_time_pc: tracking.pose_time_pc,
            target_display_time_pc: tracking.target_display_time_pc,
            mapping_uncertainty: tracking.mapping_uncertainty,
            head: tracking.source.head,
        };
        match self.slot.try_publish(update) {
            Ok(_) => {
                self.report.published = self.report.published.saturating_add(1);
                TrackingSubmit::Accepted
            }
            Err(SlotError::Busy) => {
                self.report.busy = self.report.busy.saturating_add(1);
                TrackingSubmit::Busy
            }
            Err(_) => {
                self.slot
                    .invalidate(InvalidationReason::SpatialMappingUnavailable);
                self.report.rejected = self.report.rejected.saturating_add(1);
                TrackingSubmit::Unavailable
            }
        }
    }

    fn clear_tracking(&mut self) {
        self.slot.invalidate(InvalidationReason::TrackingExpired);
        self.report.clears = self.report.clears.saturating_add(1);
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use snail_core::{
        ClockDomain, DurationNs, Pose, PoseComponentState, PoseSample, PoseValidity, SessionId,
        TimestampNs, TrackingSnapshot,
    };
    use snail_local_ipc::SlotSnapshot;
    use std::io::Write;
    use std::os::unix::fs::DirBuilderExt;
    use std::os::unix::net::UnixStream;
    use std::time::Instant;

    fn tracking(generation: u32) -> RuntimeTracking {
        let headset = TimestampNs::new(ClockDomain::Headset, 100);
        let pc = TimestampNs::new(ClockDomain::Pc, 1000);
        RuntimeTracking {
            session_id: SessionId::new(9),
            sequence: 10,
            source: TrackingSnapshot {
                observed_time: headset,
                pose_time: headset,
                target_display_time: headset,
                reference_space_generation: ReferenceSpaceGeneration::new(generation).unwrap(),
                head: PoseSample {
                    pose: Pose::IDENTITY,
                    validity: PoseValidity {
                        position: PoseComponentState::Tracked,
                        orientation: PoseComponentState::Tracked,
                        linear_velocity_valid: false,
                        angular_velocity_valid: false,
                    },
                    predicted: false,
                },
                controllers: [None, None],
            },
            received_at_pc: pc,
            observed_at_pc: pc,
            pose_time_pc: pc,
            target_display_time_pc: pc,
            mapping_revision: 7,
            mapping_uncertainty: DurationNs::new(2),
        }
    }

    #[test]
    fn runtime_tracking_preserves_provenance_and_recenter_or_clear_invalidates_it() {
        let slot = Arc::new(LatestPoseSlot::default());
        let mut sink = IpcTrackingSink::new(
            slot.clone(),
            PoseSourceBinding {
                source_space_id: 3,
                generation: ReferenceSpaceGeneration::INITIAL,
                spatial_transform_revision: 4,
            },
        )
        .unwrap();
        assert_eq!(
            sink.try_submit_tracking(tracking(1)),
            TrackingSubmit::Accepted
        );
        let SlotSnapshot::Sample(update) = slot.try_snapshot().unwrap() else {
            panic!("no published sample");
        };
        assert_eq!(update.source, PoseSource::QuestM6);
        assert_eq!(update.source_space_id, 3);
        assert_eq!(update.clock_mapping_revision, 7);
        assert_eq!(update.spatial_transform_revision, 4);
        assert_eq!(update.observed_at_headset.as_nanos(), 100);
        assert_eq!(update.observed_at_pc.as_nanos(), 1000);
        assert_eq!(
            sink.try_submit_tracking(tracking(2)),
            TrackingSubmit::Unavailable
        );
        assert_eq!(
            slot.try_snapshot(),
            Ok(SlotSnapshot::Invalidated(
                InvalidationReason::ReferenceSpaceChanged
            ))
        );
        sink.clear_tracking();
        assert_eq!(
            slot.try_snapshot(),
            Ok(SlotSnapshot::Invalidated(
                InvalidationReason::TrackingExpired
            ))
        );
    }

    #[test]
    fn service_preserves_existing_socket_and_stops_a_partial_request_within_timeout() {
        let suffix = crate::pose_ipc::ServerEpoch::generate().unwrap().as_bytes();
        let directory = std::env::temp_dir().join(format!(
            "sx-service-{}-{:x}",
            std::process::id(),
            u64::from_le_bytes(suffix[..8].try_into().unwrap())
        ));
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&directory)
            .unwrap();
        let socket = directory.join("pose.sock");
        let service = PoseIpcService::bind(&socket).unwrap();
        assert!(PoseIpcService::bind(&socket).is_err());
        let mut stream = UnixStream::connect(&socket).unwrap();
        stream.write_all(b"S").unwrap();
        let started = Instant::now();
        while service.report.lock().unwrap().connections == 0 {
            assert!(started.elapsed() < Duration::from_secs(1));
            std::thread::sleep(Duration::from_millis(1));
        }
        let shutdown = Instant::now();
        let report = service.shutdown().unwrap();
        assert_eq!(report.connections, 1);
        assert!(shutdown.elapsed() < Duration::from_secs(1));
        assert!(!socket.exists());
        drop(stream);
        fs::remove_dir(directory).unwrap();
    }
}
