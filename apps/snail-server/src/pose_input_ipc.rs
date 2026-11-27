//! Canal A v2 IPC service: newest head pose + Touch Plus controllers + nonblocking haptics.

use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use snail_core::{touch_plus_buttons, ControllerId, PoseSample, SessionId};
use snail_local_ipc::{
    bind_v2_listener, serve_v2_connection_until, HapticPulseCmd, InvalidationReason,
    LatestPoseInputSlot, PoseSource, PoseUpdate, ServerEpoch, SlotError, TouchPlusControllerState,
    MAX_HAPTIC_COMMANDS,
};
use snail_protocol::ControllerState;
use snail_runtime::{RuntimeTracking, TrackingSink, TrackingSubmit};

use crate::controller_guard::ControllerGuard;
use crate::socket_guard::{validate_private_socket_parent, OwnedSocketPath};
use crate::{
    IpcTrackingReport, LatestTracking, LiveTrackingSink, PoseServiceReport, PoseSourceBinding,
};

fn drain_haptics_from_slot(slot: &LatestPoseInputSlot) -> Vec<HapticPulseCmd> {
    let mut out = Vec::new();
    for _ in 0..MAX_HAPTIC_COMMANDS {
        match slot.try_pop_haptic() {
            Ok(Some(cmd)) => out.push(cmd),
            Ok(None) | Err(_) => break,
        }
    }
    out
}

const IO_TIMEOUT: Duration = Duration::from_millis(100);
const MAX_CONCURRENT_CLIENTS: usize = 8;

fn reap_finished_clients(clients: &mut Vec<JoinHandle<()>>) {
    while let Some(pos) = clients.iter().position(JoinHandle::is_finished) {
        let _ = clients.swap_remove(pos).join();
    }
}

/// Serves Canal A v2 connections (`PoseV2Client` / `snail-vrclient`) on bounded worker threads.
pub struct PoseInputIpcService {
    slot: Arc<LatestPoseInputSlot>,
    stop: Arc<AtomicBool>,
    report: Arc<Mutex<PoseServiceReport>>,
    thread: Option<JoinHandle<io::Result<()>>>,
    epoch: ServerEpoch,
    _socket: OwnedSocketPath,
}

impl PoseInputIpcService {
    /// Binds a Unix socket inside an existing private (`0700`) directory.
    pub fn bind(path: impl AsRef<Path>) -> io::Result<Self> {
        let path = path.as_ref();
        validate_private_socket_parent(path, "pose input socket")?;
        let epoch = ServerEpoch::generate()?;
        let listener = bind_v2_listener(path)?;
        let owned_socket = OwnedSocketPath::from_bound(path)?;
        listener.set_nonblocking(true)?;

        let slot = Arc::new(LatestPoseInputSlot::default());
        let stop = Arc::new(AtomicBool::new(false));
        let report = Arc::new(Mutex::new(PoseServiceReport::default()));
        let (worker_slot, worker_stop, worker_report) =
            (slot.clone(), stop.clone(), report.clone());

        let thread = thread::Builder::new()
            .name("snailxr-pose-input-service".into())
            .spawn(move || {
                let mut client_threads: Vec<JoinHandle<()>> =
                    Vec::with_capacity(MAX_CONCURRENT_CLIENTS);
                while !worker_stop.load(Ordering::Acquire) {
                    reap_finished_clients(&mut client_threads);
                    if client_threads.len() >= MAX_CONCURRENT_CLIENTS {
                        thread::park_timeout(Duration::from_millis(2));
                        continue;
                    }
                    match listener.accept() {
                        Ok((stream, _peer)) => {
                            if let Ok(mut guard) = worker_report.lock() {
                                guard.connections = guard.connections.saturating_add(1);
                            }
                            let c_slot = worker_slot.clone();
                            let c_stop = worker_stop.clone();
                            let c_report = worker_report.clone();
                            match thread::Builder::new()
                                .name("snailxr-pose-ipc-client".into())
                                .spawn(move || {
                                    let result = stream
                                        .set_read_timeout(Some(IO_TIMEOUT))
                                        .and_then(|()| stream.set_write_timeout(Some(IO_TIMEOUT)))
                                        .and_then(|()| {
                                            serve_v2_connection_until(
                                                stream, epoch, &c_slot, &c_stop,
                                            )
                                        });
                                    if let Ok(mut guard) = c_report.lock() {
                                        match result {
                                            Ok(conn) => guard.include(conn),
                                            Err(_) => {
                                                guard.connection_errors =
                                                    guard.connection_errors.saturating_add(1)
                                            }
                                        }
                                    }
                                }) {
                                Ok(handle) => client_threads.push(handle),
                                Err(_) => {
                                    if let Ok(mut guard) = worker_report.lock() {
                                        guard.connection_errors =
                                            guard.connection_errors.saturating_add(1);
                                    }
                                }
                            }
                        }
                        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                            thread::park_timeout(Duration::from_millis(1));
                        }
                        Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                        Err(error) => {
                            for handle in client_threads {
                                let _ = handle.join();
                            }
                            return Err(error);
                        }
                    }
                }
                for handle in client_threads {
                    let _ = handle.join();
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

    pub fn slot(&self) -> Arc<LatestPoseInputSlot> {
        self.slot.clone()
    }

    pub fn epoch(&self) -> ServerEpoch {
        self.epoch
    }

    /// Nonblocking pop of the oldest pending haptic pulse command emitted by `snail-vrclient`.
    pub fn try_pop_haptic(&self) -> Result<Option<HapticPulseCmd>, SlotError> {
        self.slot.try_pop_haptic()
    }

    /// Drains all currently queued haptic pulse commands (up to ring capacity) without blocking.
    pub fn drain_haptics(&self) -> Vec<HapticPulseCmd> {
        drain_haptics_from_slot(&self.slot)
    }

    pub fn shutdown(mut self) -> io::Result<PoseServiceReport> {
        self.stop_worker()?;
        self.report
            .lock()
            .map(|guard| *guard)
            .map_err(|_| io::Error::other("pose input service report is poisoned"))
    }

    fn stop_worker(&mut self) -> io::Result<()> {
        self.slot.invalidate(InvalidationReason::ServerStopping);
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            thread.thread().unpark();
            thread
                .join()
                .map_err(|_| io::Error::other("pose input service thread panicked"))??;
        }
        Ok(())
    }
}

impl Drop for PoseInputIpcService {
    fn drop(&mut self) {
        let _ = self.stop_worker();
    }
}

/// Nonblocking tracking sink publishing both head poses and Touch Plus controller state to Canal A v2.
pub struct PoseInputTrackingSink {
    slot: Arc<LatestPoseInputSlot>,
    binding: PoseSourceBinding,
    latest_controllers: [TouchPlusControllerState; 2],
    udp_haptics_enabled: bool,
    dynamic_generation: bool,
    last_session_id: Option<SessionId>,
    report: IpcTrackingReport,
    /// Setting 37 (`controller_safeguards`), shared with the settings applier.
    safeguards: Option<Arc<AtomicBool>>,
    guard: ControllerGuard,
    guard_epoch: Instant,
}

impl PoseInputTrackingSink {
    pub fn new(slot: Arc<LatestPoseInputSlot>, binding: PoseSourceBinding) -> Self {
        Self {
            slot,
            binding,
            latest_controllers: [TouchPlusControllerState::DISCONNECTED; 2],
            udp_haptics_enabled: false,
            dynamic_generation: false,
            last_session_id: None,
            report: IpcTrackingReport::default(),
            safeguards: None,
            guard: ControllerGuard::new(),
            guard_epoch: Instant::now(),
        }
    }

    /// Reads the controller tracking-loss safeguards switch (setting 37) from
    /// `flag` on every publish. Without it the guard stays off.
    pub fn with_controller_safeguards(mut self, flag: Arc<AtomicBool>) -> Self {
        self.safeguards = Some(flag);
        self
    }

    /// Enables nonblocking draining of queued Canal A v2 haptics into the UDP loop.
    pub fn with_udp_haptics(mut self) -> Self {
        self.udp_haptics_enabled = true;
        self
    }

    /// Accepts monotonic headset `reference_space_generation` advances (e.g. Meta
    /// recenter or guardian reset) instead of permanently invalidating the slot.
    pub fn with_dynamic_generation(mut self) -> Self {
        self.dynamic_generation = true;
        self
    }

    pub fn report(&self) -> IpcTrackingReport {
        self.report
    }

    /// Updates cached Touch Plus button/axis/pose state directly from the validated UDP tracking packet.
    pub fn update_controllers_from_packet(&mut self, controllers: [Option<ControllerState>; 2]) {
        let mut next = [TouchPlusControllerState::DISCONNECTED; 2];
        for ctrl in controllers.into_iter().flatten() {
            let slot_idx = if ctrl.controller_id == ControllerId::LEFT {
                0
            } else if ctrl.controller_id == ControllerId::RIGHT {
                1
            } else {
                continue;
            };
            let (buttons_pressed, buttons_touched) =
                touch_plus_buttons::unpack_wire_buttons(ctrl.buttons);
            let state = TouchPlusControllerState {
                connected: true,
                sample: ctrl.tracked_pose.into(),
                buttons_pressed,
                buttons_touched,
                trigger: ctrl.trigger.clamp(0.0, 1.0),
                grip: ctrl.grip.clamp(0.0, 1.0),
                thumbstick: [
                    ctrl.thumbstick[0].clamp(-1.0, 1.0),
                    ctrl.thumbstick[1].clamp(-1.0, 1.0),
                ],
            };
            if state.is_well_formed() {
                next[slot_idx] = state;
            }
        }
        self.latest_controllers = next;
    }

    /// Publishes both a UDP `LatestTracking` snapshot (including buttons/axes) and mapped `RuntimeTracking`.
    pub fn publish_latest(
        &mut self,
        _session_id: SessionId,
        latest: LatestTracking,
        tracking: RuntimeTracking,
    ) -> TrackingSubmit {
        self.update_controllers_from_packet(latest.packet.controllers);
        self.try_submit_tracking(tracking)
    }

    /// The controllers to publish: the cached state, with the tracking-loss
    /// safeguards applied when setting 37 is on. Applied once per publish, after
    /// both the UDP packet and the runtime sync have written the poses, and never
    /// stored back, so the cache always holds what the headset sent.
    fn guarded_controllers(&mut self, head: &PoseSample) -> [TouchPlusControllerState; 2] {
        let mut controllers = self.latest_controllers;
        let enabled = self
            .safeguards
            .as_ref()
            .is_some_and(|flag| flag.load(Ordering::Relaxed));
        self.guard.set_enabled(enabled);
        if !enabled {
            return controllers;
        }
        let now = self.guard_epoch.elapsed();
        self.guard.update_head(head);
        for (side, controller) in controllers.iter_mut().enumerate() {
            controller.sample =
                self.guard
                    .filter(side, now, controller.connected, controller.sample);
        }
        controllers
    }

    fn sync_controller_poses_from_runtime(&mut self, tracking: &RuntimeTracking) {
        for entry in tracking.source.controllers.into_iter().flatten() {
            let idx = if entry.controller_id == ControllerId::LEFT {
                0
            } else if entry.controller_id == ControllerId::RIGHT {
                1
            } else {
                continue;
            };
            if !self.latest_controllers[idx].connected {
                self.latest_controllers[idx] = TouchPlusControllerState {
                    connected: true,
                    sample: entry.pose,
                    ..TouchPlusControllerState::DISCONNECTED
                };
            } else {
                self.latest_controllers[idx].sample = entry.pose;
            }
        }
    }
}

impl TrackingSink for PoseInputTrackingSink {
    fn try_submit_tracking(&mut self, tracking: RuntimeTracking) -> TrackingSubmit {
        if tracking.is_well_formed() {
            let new_session = self
                .last_session_id
                .is_some_and(|prev| prev != tracking.session_id);
            if new_session {
                // Held poses and the speed gate do not survive a new session.
                self.guard.reset();
            }
            if self.dynamic_generation
                && (new_session || tracking.reference_space_generation() > self.binding.generation)
            {
                self.guard.reset();
                let prev = self.binding.generation.get();
                self.binding.generation = tracking.reference_space_generation();
                eprintln!(
                    "snail-server: headset reference-space generation {} -> {} (session={})",
                    prev,
                    self.binding.generation.get(),
                    tracking.session_id.get(),
                );
            }
            self.last_session_id = Some(tracking.session_id);
        }
        if !tracking.is_well_formed()
            || self.binding.source_space_id == 0
            || self.binding.spatial_transform_revision == 0
            || tracking.reference_space_generation() != self.binding.generation
        {
            self.slot
                .invalidate(InvalidationReason::SpatialMappingUnavailable);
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
        self.sync_controller_poses_from_runtime(&tracking);
        let controllers = self.guarded_controllers(&tracking.source.head);
        let _ = self
            .slot
            .try_publish_controllers(controllers[0], controllers[1]);
        match self.slot.try_publish_head(update) {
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
        self.latest_controllers = [TouchPlusControllerState::DISCONNECTED; 2];
        self.guard.reset();
        self.slot.invalidate(InvalidationReason::TrackingExpired);
        self.report.clears = self.report.clears.saturating_add(1);
    }
}

impl LiveTrackingSink for PoseInputTrackingSink {
    fn submit_latest_tracking(
        &mut self,
        session_id: SessionId,
        latest: LatestTracking,
        tracking: RuntimeTracking,
    ) -> TrackingSubmit {
        self.publish_latest(session_id, latest, tracking)
    }

    fn drain_pending_haptics(&self) -> Vec<HapticPulseCmd> {
        if self.udp_haptics_enabled {
            drain_haptics_from_slot(&self.slot)
        } else {
            Vec::new()
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    use snail_core::{
        ClockDomain, ControllerPoseSample, DurationNs, Pose, PoseComponentState, PoseSample,
        PoseValidity, ReferenceSpaceGeneration, SessionId, TimestampNs, TrackingSnapshot,
    };
    use snail_local_ipc::{touch_plus_buttons, PoseCursor, PoseReplyState, PoseV2Client};
    use snail_protocol::{ControllerState, PoseFlags, TrackedPose};

    use super::*;

    struct TempDir(PathBuf);
    impl TempDir {
        fn new(name: &str, mode: u32) -> Self {
            let suffix = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos();
            let dir =
                std::env::temp_dir().join(format!("{name}_{}_{}", std::process::id(), suffix));
            fs::create_dir_all(&dir).unwrap();
            fs::set_permissions(&dir, fs::Permissions::from_mode(mode)).unwrap();
            Self(dir)
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn v2_socket_requires_private_0700_dir() {
        let dir = TempDir::new("snailxr_v2_perm", 0o755);
        let sock = dir.0.join("pose_v2.sock");
        assert!(PoseInputIpcService::bind(&sock).is_err());
    }

    #[test]
    fn v2_service_serves_head_controllers_and_pops_haptics() {
        let dir = TempDir::new("snailxr_v2_srv", 0o700);
        let sock = dir.0.join("pose_v2.sock");
        let service = PoseInputIpcService::bind(&sock).expect("bind pose input service");

        let mut sink = PoseInputTrackingSink::new(
            service.slot(),
            PoseSourceBinding {
                source_space_id: 1,
                generation: ReferenceSpaceGeneration::INITIAL,
                spatial_transform_revision: 1,
            },
        );
        let hs = |ns| TimestampNs::new(ClockDomain::Headset, ns);
        let pc = |ns| TimestampNs::new(ClockDomain::Pc, ns);
        let head = PoseSample {
            pose: Pose {
                orientation: [0.0, 0.0, 0.0, 1.0],
                position: [0.1, 1.6, -0.3],
                ..Pose::IDENTITY
            },
            validity: PoseValidity {
                position: PoseComponentState::Tracked,
                orientation: PoseComponentState::Tracked,
                linear_velocity_valid: false,
                angular_velocity_valid: false,
            },
            predicted: false,
        };
        let left_pose = TrackedPose {
            pose: Pose {
                orientation: [0.0, 0.0, 0.0, 1.0],
                position: [-0.25, 1.1, -0.4],
                ..Pose::IDENTITY
            },
            flags: PoseFlags::POSITION_VALID
                .union(PoseFlags::POSITION_TRACKED)
                .union(PoseFlags::ORIENTATION_VALID)
                .union(PoseFlags::ORIENTATION_TRACKED),
        };
        sink.update_controllers_from_packet([
            Some(ControllerState {
                controller_id: ControllerId::LEFT,
                tracked_pose: left_pose,
                buttons: touch_plus_buttons::TRIGGER_CLICK as u32,
                trigger: 0.9,
                grip: 0.25,
                thumbstick: [0.3, -0.4],
            }),
            None,
        ]);
        let rt = RuntimeTracking {
            session_id: SessionId::new(42),
            sequence: 7,
            source: TrackingSnapshot {
                observed_time: hs(100),
                pose_time: hs(200),
                target_display_time: hs(300),
                reference_space_generation: ReferenceSpaceGeneration::INITIAL,
                head,
                controllers: [
                    Some(ControllerPoseSample {
                        controller_id: ControllerId::LEFT,
                        pose: left_pose.into(),
                    }),
                    None,
                ],
            },
            received_at_pc: pc(1000),
            observed_at_pc: pc(1010),
            pose_time_pc: pc(1100),
            target_display_time_pc: pc(1200),
            mapping_revision: 1,
            mapping_uncertainty: DurationNs::new(500_000),
        };
        assert_eq!(sink.try_submit_tracking(rt), TrackingSubmit::Accepted);

        let mut client =
            PoseV2Client::connect_timeout(&sock, Duration::from_secs(1)).expect("connect v2");
        let reply = client
            .request_latest_timeout(PoseCursor::EMPTY, Duration::from_secs(1))
            .expect("request v2");
        let upd = match reply.head.state {
            PoseReplyState::Updated(u) => u,
            other => panic!("unexpected head state: {other:?}"),
        };
        assert!((upd.head.pose.position[0] - 0.1).abs() < 1e-6);
        assert!(reply.left.connected);
        assert!((reply.left.trigger - 0.9).abs() < 1e-4);
        assert_eq!(
            reply.left.buttons_pressed & touch_plus_buttons::TRIGGER_CLICK,
            touch_plus_buttons::TRIGGER_CLICK
        );
        assert!(!reply.right.connected);

        let cursor = PoseCursor::EMPTY.after(reply.head);
        let cmd = HapticPulseCmd {
            controller: 0,
            start_offset_s: 0.0,
            duration_s: 0.05,
            frequency_hz: 160.0,
            amplitude: 0.75,
        };
        let _ = client
            .send_haptic_timeout(cursor, cmd, Duration::from_secs(1))
            .expect("send haptic");
        drop(client);
        let haptics = service.drain_haptics();
        assert_eq!(haptics.len(), 1);
        assert!((haptics[0].amplitude - 0.75).abs() < 1e-4);

        let rep = service.shutdown().expect("shutdown");
        assert!(rep.requests >= 2);
        assert!(!sock.exists());
    }

    fn safeguard_sink(flag: &Arc<AtomicBool>) -> (PoseInputTrackingSink, Arc<LatestPoseInputSlot>) {
        let slot = Arc::new(LatestPoseInputSlot::default());
        let sink = PoseInputTrackingSink::new(
            Arc::clone(&slot),
            PoseSourceBinding {
                source_space_id: 1,
                generation: ReferenceSpaceGeneration::INITIAL,
                spatial_transform_revision: 1,
            },
        )
        .with_controller_safeguards(Arc::clone(flag));
        (sink, slot)
    }

    fn safeguard_tracking(sequence: u32, left: PoseSample) -> RuntimeTracking {
        let hs = |ns| TimestampNs::new(ClockDomain::Headset, ns);
        let pc = |ns| TimestampNs::new(ClockDomain::Pc, ns);
        let tracked = PoseValidity {
            position: PoseComponentState::Tracked,
            orientation: PoseComponentState::Tracked,
            linear_velocity_valid: false,
            angular_velocity_valid: false,
        };
        RuntimeTracking {
            session_id: SessionId::new(5),
            sequence,
            source: TrackingSnapshot {
                observed_time: hs(100),
                pose_time: hs(200),
                target_display_time: hs(300),
                reference_space_generation: ReferenceSpaceGeneration::INITIAL,
                head: PoseSample {
                    pose: Pose {
                        position: [0.0, 1.6, 0.0],
                        ..Pose::IDENTITY
                    },
                    validity: tracked,
                    predicted: false,
                },
                controllers: [
                    Some(ControllerPoseSample {
                        controller_id: ControllerId::LEFT,
                        pose: left,
                    }),
                    None,
                ],
            },
            received_at_pc: pc(1000),
            observed_at_pc: pc(1010),
            pose_time_pc: pc(1100),
            target_display_time_pc: pc(1200),
            mapping_revision: 1,
            mapping_uncertainty: DurationNs::new(500_000),
        }
    }

    fn left_sample(position: [f32; 3], position_state: PoseComponentState) -> PoseSample {
        PoseSample {
            pose: Pose {
                position,
                linear_velocity: [4.0, 0.0, 0.0],
                ..Pose::IDENTITY
            },
            validity: PoseValidity {
                position: position_state,
                orientation: PoseComponentState::Tracked,
                linear_velocity_valid: true,
                angular_velocity_valid: false,
            },
            predicted: false,
        }
    }

    fn published_left(slot: &LatestPoseInputSlot) -> TouchPlusControllerState {
        slot.try_snapshot().expect("snapshot").1[0]
    }

    #[test]
    fn controller_safeguards_hold_a_lost_controller_only_when_enabled() {
        let flag = Arc::new(AtomicBool::new(false));
        let (mut sink, slot) = safeguard_sink(&flag);
        let good = left_sample([-0.25, 1.2, -0.4], PoseComponentState::Tracked);
        let flying = left_sample([2.0, 1.2, -0.4], PoseComponentState::Valid);

        // Off: Meta's extrapolation reaches the slot untouched, as before MB-4.
        assert_eq!(
            sink.try_submit_tracking(safeguard_tracking(1, good)),
            TrackingSubmit::Accepted
        );
        assert_eq!(published_left(&slot).sample, good);
        sink.try_submit_tracking(safeguard_tracking(2, flying));
        assert_eq!(published_left(&slot).sample, flying);

        // On: the same loss is held where the controller last was tracked.
        flag.store(true, Ordering::Relaxed);
        sink.try_submit_tracking(safeguard_tracking(3, good));
        assert_eq!(published_left(&slot).sample, good);
        sink.try_submit_tracking(safeguard_tracking(4, flying));
        let held = published_left(&slot).sample;
        assert_eq!(held.pose.position, good.pose.position);
        assert_eq!(held.validity.position, PoseComponentState::Valid);
        assert!(!held.validity.linear_velocity_valid);
        assert_eq!(held.pose.linear_velocity, [0.0; 3]);

        // Off again: raw data returns at once (the guard keeps no state).
        flag.store(false, Ordering::Relaxed);
        sink.try_submit_tracking(safeguard_tracking(5, flying));
        assert_eq!(published_left(&slot).sample, flying);
    }

    #[test]
    fn controller_safeguards_are_off_without_a_flag() {
        let slot = Arc::new(LatestPoseInputSlot::default());
        let mut sink = PoseInputTrackingSink::new(
            Arc::clone(&slot),
            PoseSourceBinding {
                source_space_id: 1,
                generation: ReferenceSpaceGeneration::INITIAL,
                spatial_transform_revision: 1,
            },
        );
        let flying = left_sample([2.0, 1.2, -0.4], PoseComponentState::Valid);
        sink.try_submit_tracking(safeguard_tracking(1, flying));
        sink.try_submit_tracking(safeguard_tracking(2, flying));
        assert_eq!(published_left(&slot).sample, flying);
    }

    #[test]
    fn v2_service_serves_multiple_concurrent_clients() {
        let dir = TempDir::new("snailxr_v2_multi", 0o700);
        let sock = dir.0.join("pose_v2.sock");
        let service = PoseInputIpcService::bind(&sock).expect("bind pose input service");

        let mut sink = PoseInputTrackingSink::new(
            service.slot(),
            PoseSourceBinding {
                source_space_id: 1,
                generation: ReferenceSpaceGeneration::INITIAL,
                spatial_transform_revision: 1,
            },
        );
        let hs = |ns| TimestampNs::new(ClockDomain::Headset, ns);
        let pc = |ns| TimestampNs::new(ClockDomain::Pc, ns);
        let head = PoseSample {
            pose: Pose {
                orientation: [0.0, 0.0, 0.0, 1.0],
                position: [0.25, 1.5, -0.1],
                ..Pose::IDENTITY
            },
            validity: PoseValidity {
                position: PoseComponentState::Tracked,
                orientation: PoseComponentState::Tracked,
                linear_velocity_valid: false,
                angular_velocity_valid: false,
            },
            predicted: false,
        };
        let rt = RuntimeTracking {
            session_id: SessionId::new(9),
            sequence: 11,
            source: TrackingSnapshot {
                observed_time: hs(100),
                pose_time: hs(200),
                target_display_time: hs(300),
                reference_space_generation: ReferenceSpaceGeneration::INITIAL,
                head,
                controllers: [None, None],
            },
            received_at_pc: pc(1000),
            observed_at_pc: pc(1010),
            pose_time_pc: pc(1100),
            target_display_time_pc: pc(1200),
            mapping_revision: 1,
            mapping_uncertainty: DurationNs::new(500_000),
        };
        assert_eq!(sink.try_submit_tracking(rt), TrackingSubmit::Accepted);

        let mut client_helper =
            PoseV2Client::connect_timeout(&sock, Duration::from_secs(1)).expect("connect helper");
        let r_a = client_helper
            .request_latest_timeout(PoseCursor::EMPTY, Duration::from_secs(1))
            .expect("helper request");
        assert!(matches!(r_a.head.state, PoseReplyState::Updated(_)));

        // Keep `client_helper` open while a second client connects and polls concurrently.
        let mut client_game =
            PoseV2Client::connect_timeout(&sock, Duration::from_millis(250)).expect("connect game");
        let r_b = client_game
            .request_latest_timeout(PoseCursor::EMPTY, Duration::from_millis(250))
            .expect("game request");
        match r_b.head.state {
            PoseReplyState::Updated(u) => {
                assert_eq!(u.sequence, 11);
                assert!((u.head.pose.position[0] - 0.25).abs() < 1e-6);
            }
            other => panic!("expected Updated for concurrent second client, got {other:?}"),
        }
        assert!(matches!(
            client_helper
                .request_latest_timeout(
                    PoseCursor::EMPTY.after(r_a.head),
                    Duration::from_millis(250)
                )
                .expect("helper second request")
                .head
                .state,
            PoseReplyState::Unchanged(_)
        ));

        drop(client_game);
        drop(client_helper);
        let rep = service.shutdown().expect("shutdown");
        assert!(rep.connections >= 2);
        assert!(rep.requests >= 3);
    }

    #[test]
    fn dynamic_generation_accepts_recenter_advances_and_rejects_regressive_gen() {
        let dir = TempDir::new("snailxr_v2_dyn_gen", 0o700);
        let sock = dir.0.join("pose_v2.sock");
        let service = PoseInputIpcService::bind(&sock).expect("bind pose input service");
        let binding = PoseSourceBinding {
            source_space_id: 1,
            generation: ReferenceSpaceGeneration::INITIAL,
            spatial_transform_revision: 1,
        };
        let mut sink = PoseInputTrackingSink::new(service.slot(), binding).with_dynamic_generation();
        let hs = |ns| TimestampNs::new(ClockDomain::Headset, ns);
        let pc = |ns| TimestampNs::new(ClockDomain::Pc, ns);

        let make_rt = |seq: u32, gen: u32| {
            let head = PoseSample {
                pose: Pose {
                    orientation: [0.0, 0.0, 0.0, 1.0],
                    position: [0.0, 1.6, 0.0],
                    ..Pose::IDENTITY
                },
                validity: PoseValidity {
                    position: PoseComponentState::Tracked,
                    orientation: PoseComponentState::Tracked,
                    linear_velocity_valid: false,
                    angular_velocity_valid: false,
                },
                predicted: false,
            };
            RuntimeTracking {
                session_id: SessionId::new(1),
                sequence: seq,
                source: TrackingSnapshot {
                    observed_time: hs(100 * u64::from(seq)),
                    pose_time: hs(100 * u64::from(seq) + 10),
                    target_display_time: hs(100 * u64::from(seq) + 20),
                    reference_space_generation: ReferenceSpaceGeneration::new(gen).unwrap(),
                    head,
                    controllers: [None, None],
                },
                received_at_pc: pc(1000 * u64::from(seq)),
                observed_at_pc: pc(1000 * u64::from(seq) + 10),
                pose_time_pc: pc(1000 * u64::from(seq) + 20),
                target_display_time_pc: pc(1000 * u64::from(seq) + 30),
                mapping_revision: 1,
                mapping_uncertainty: DurationNs::new(500_000),
            }
        };

        assert_eq!(sink.try_submit_tracking(make_rt(1, 1)), TrackingSubmit::Accepted);
        // Meta recenter advances generation 1 -> 2 -> 3: must stay accepted!
        assert_eq!(sink.try_submit_tracking(make_rt(2, 2)), TrackingSubmit::Accepted);
        assert_eq!(sink.try_submit_tracking(make_rt(3, 3)), TrackingSubmit::Accepted);
        // Stale packet from older generation 2 must still be rejected.
        assert_eq!(sink.try_submit_tracking(make_rt(4, 2)), TrackingSubmit::Unavailable);

        // Reconnect with a new headset SessionId and a lower generation (e.g. 3 -> 2
        // after restarting or reinstalling the Quest app) must rebind and accept!
        let mut reconnected = make_rt(1, 2);
        reconnected.session_id = SessionId::new(2);
        assert_eq!(sink.try_submit_tracking(reconnected), TrackingSubmit::Accepted);
        // Stale generation within the new session is still rejected.
        let mut stale_in_new = make_rt(2, 1);
        stale_in_new.session_id = SessionId::new(2);
        assert_eq!(sink.try_submit_tracking(stale_in_new), TrackingSubmit::Unavailable);
        let _ = service.shutdown();
    }
}
