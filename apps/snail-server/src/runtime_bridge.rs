//! Single-slot, nonblocking tracking handoff from validated wire state to a PC runtime.

use snail_core::{
    ClockDomain, ControllerPoseSample, DurationNs, ReferenceSpaceGeneration, SessionId,
    TimestampNs, TrackingSnapshot,
};
use snail_local_ipc::HapticPulseCmd;
use snail_runtime::{RuntimeTracking, TrackingSink, TrackingSubmit};

use crate::LatestTracking;

/// Tracking sink capability extension for live PCVR runs that consume full
/// `LatestTracking` controller snapshots and emit haptic pulses.
pub trait LiveTrackingSink: TrackingSink {
    fn submit_latest_tracking(
        &mut self,
        _session_id: SessionId,
        _latest: LatestTracking,
        tracking: RuntimeTracking,
    ) -> TrackingSubmit {
        self.try_submit_tracking(tracking)
    }

    fn drain_pending_haptics(&self) -> Vec<HapticPulseCmd> {
        Vec::new()
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct RuntimeBridgeReport {
    pub submitted: u64,
    pub busy: u64,
    pub unavailable: u64,
    pub unmapped: u64,
    pub invalid_timing: u64,
    pub clears: u64,
    pub generation_changes: u64,
}

/// Holds only identity/counters; the receiver itself retains the newest sample.
#[derive(Default)]
pub struct RuntimeTrackingBridge {
    last_submitted_sequence: Option<u32>,
    last_unusable_sequence: Option<u32>,
    last_generation: Option<u32>,
    active: bool,
    report: RuntimeBridgeReport,
}

impl RuntimeTrackingBridge {
    /// Clears any state left by an earlier network session.
    pub fn begin(&mut self, sink: &mut dyn TrackingSink) {
        sink.clear_tracking();
        self.report.clears = self.report.clears.saturating_add(1);
        self.last_submitted_sequence = None;
        self.last_unusable_sequence = None;
        self.last_generation = None;
        self.active = false;
    }

    /// Tries the receiver's current newest value. `Busy` leaves no extra queue.
    pub fn poll(
        &mut self,
        session_id: SessionId,
        latest: Option<LatestTracking>,
        sink: &mut dyn TrackingSink,
    ) {
        self.poll_with(session_id, latest, sink, |s, _, _, sample| {
            s.try_submit_tracking(sample)
        });
    }

    /// Live PCVR variant forwarding full `LatestTracking` snapshots (with controller buttons/axes).
    pub fn poll_live(
        &mut self,
        session_id: SessionId,
        latest: Option<LatestTracking>,
        sink: &mut dyn LiveTrackingSink,
    ) {
        self.poll_with(session_id, latest, sink, |s, sid, raw, sample| {
            s.submit_latest_tracking(sid, raw, sample)
        });
    }

    fn poll_with<S, F>(
        &mut self,
        session_id: SessionId,
        latest: Option<LatestTracking>,
        sink: &mut S,
        mut submit_sink: F,
    ) where
        S: TrackingSink + ?Sized,
        F: FnMut(&mut S, SessionId, LatestTracking, RuntimeTracking) -> TrackingSubmit,
    {
        let Some(latest) = latest else {
            self.clear_if_active(sink);
            self.last_unusable_sequence = None;
            return;
        };
        let Some(generation) = latest.packet.reference_space_generation else {
            self.clear_if_active(sink);
            self.report.invalid_timing = self.report.invalid_timing.saturating_add(1);
            return;
        };

        if self.last_generation != Some(generation) {
            if self.last_generation.is_some() {
                self.report.generation_changes = self.report.generation_changes.saturating_add(1);
            }
            self.clear_if_active(sink);
            self.last_generation = Some(generation);
            self.last_submitted_sequence = None;
            self.last_unusable_sequence = None;
        }
        let sequence = latest.packet.sequence.get();
        if self.last_submitted_sequence == Some(sequence)
            || self.last_unusable_sequence == Some(sequence)
        {
            return;
        }

        let Some(sample) = build_sample(session_id, latest) else {
            self.clear_if_active(sink);
            self.last_unusable_sequence = Some(sequence);
            if latest.mapped_observed_at.is_none() {
                self.report.unmapped = self.report.unmapped.saturating_add(1);
            } else {
                self.report.invalid_timing = self.report.invalid_timing.saturating_add(1);
            }
            return;
        };
        match submit_sink(sink, session_id, latest, sample) {
            TrackingSubmit::Accepted => {
                self.last_submitted_sequence = Some(sample.sequence);
                self.last_unusable_sequence = None;
                self.active = true;
                self.report.submitted = self.report.submitted.saturating_add(1);
            }
            TrackingSubmit::Busy => {
                self.report.busy = self.report.busy.saturating_add(1);
            }
            TrackingSubmit::Unavailable => {
                self.clear_if_active(sink);
                self.report.unavailable = self.report.unavailable.saturating_add(1);
            }
        }
    }

    pub fn end(&mut self, sink: &mut dyn TrackingSink) {
        sink.clear_tracking();
        self.report.clears = self.report.clears.saturating_add(1);
        self.active = false;
        self.last_submitted_sequence = None;
        self.last_unusable_sequence = None;
        self.last_generation = None;
    }

    pub fn report(&self) -> RuntimeBridgeReport {
        self.report
    }

    fn clear_if_active<S: TrackingSink + ?Sized>(&mut self, sink: &mut S) {
        if self.active {
            sink.clear_tracking();
            self.report.clears = self.report.clears.saturating_add(1);
            self.active = false;
            self.last_submitted_sequence = None;
        }
    }
}

fn build_sample(session_id: SessionId, latest: LatestTracking) -> Option<RuntimeTracking> {
    let mapped_observed = latest.mapped_observed_at?;
    let generation = ReferenceSpaceGeneration::new(latest.packet.reference_space_generation?)?;
    let source = TrackingSnapshot {
        observed_time: latest.packet.observed_time,
        pose_time: latest.packet.pose_time,
        target_display_time: latest.packet.target_display_time,
        reference_space_generation: generation,
        head: latest.packet.head.into(),
        controllers: latest.packet.controllers.map(|controller| {
            controller.map(|controller| ControllerPoseSample {
                controller_id: controller.controller_id,
                pose: controller.tracked_pose.into(),
            })
        }),
    };
    let sample = RuntimeTracking {
        session_id,
        sequence: latest.packet.sequence.get(),
        source,
        received_at_pc: latest.received_at,
        observed_at_pc: mapped_observed,
        pose_time_pc: map_relative(
            latest.packet.observed_time,
            mapped_observed,
            latest.packet.pose_time,
        )?,
        target_display_time_pc: map_relative(
            latest.packet.observed_time,
            mapped_observed,
            latest.packet.target_display_time,
        )?,
        mapping_revision: latest.mapping_revision?,
        mapping_uncertainty: latest.mapping_uncertainty?,
    };
    sample.is_well_formed().then_some(sample)
}

fn map_relative(
    headset_anchor: TimestampNs,
    pc_anchor: TimestampNs,
    headset_point: TimestampNs,
) -> Option<TimestampNs> {
    if headset_anchor.domain() != ClockDomain::Headset
        || headset_point.domain() != ClockDomain::Headset
        || pc_anchor.domain() != ClockDomain::Pc
    {
        return None;
    }
    if headset_point.as_nanos() >= headset_anchor.as_nanos() {
        pc_anchor.checked_add(DurationNs::new(
            headset_point.as_nanos() - headset_anchor.as_nanos(),
        ))
    } else {
        pc_anchor.checked_sub(DurationNs::new(
            headset_anchor.as_nanos() - headset_point.as_nanos(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use snail_core::{ClockDomain, DurationNs, Pose, SessionId, TimestampNs};
    use snail_protocol::{PoseFlags, Sequence, TrackedPose, TrackingPacket};
    use snail_runtime::MockRuntime;

    use super::{LatestTracking, RuntimeTrackingBridge};

    fn latest(sequence: u32, generation: u32, mapped: bool) -> LatestTracking {
        let head = TrackedPose {
            pose: Pose::IDENTITY,
            flags: PoseFlags::POSITION_VALID.union(PoseFlags::ORIENTATION_VALID),
        };
        LatestTracking {
            packet: TrackingPacket {
                sequence: Sequence::new(sequence),
                observed_time: TimestampNs::new(ClockDomain::Headset, 100),
                pose_time: TimestampNs::new(ClockDomain::Headset, 110),
                target_display_time: TimestampNs::new(ClockDomain::Headset, 130),
                reference_space_generation: Some(generation),
                head,
                controllers: [None, None],
            },
            received_at: TimestampNs::new(ClockDomain::Pc, 1_010),
            mapped_observed_at: mapped.then_some(TimestampNs::new(ClockDomain::Pc, 1_000)),
            estimated_uplink_transit: mapped.then_some(DurationNs::new(10)),
            target_lead_ns: mapped.then_some(20),
            mapping_revision: mapped.then_some(1),
            mapping_uncertainty: mapped.then_some(DurationNs::new(2)),
        }
    }

    #[test]
    fn maps_time_and_clears_on_generation_change_and_expiry() {
        let mut bridge = RuntimeTrackingBridge::default();
        let mut runtime = MockRuntime::default();
        let session = SessionId::new(1);
        bridge.begin(&mut runtime);
        bridge.poll(session, Some(latest(1, 1, true)), &mut runtime);
        let sample = runtime.latest().unwrap();
        assert_eq!(sample.pose_time_pc.as_nanos(), 1_010);
        assert_eq!(sample.target_display_time_pc.as_nanos(), 1_030);
        assert_eq!(sample.source.head.pose, Pose::IDENTITY);
        bridge.poll(session, Some(latest(2, 2, false)), &mut runtime);
        bridge.poll(session, Some(latest(2, 2, false)), &mut runtime);
        assert!(runtime.latest().is_none());
        bridge.poll(session, Some(latest(3, 2, true)), &mut runtime);
        assert_eq!(runtime.latest().unwrap().sequence, 3);
        bridge.poll(session, None, &mut runtime);
        assert!(runtime.latest().is_none());
        assert_eq!(bridge.report().generation_changes, 1);
        assert_eq!(bridge.report().unmapped, 1);
    }

    #[test]
    fn busy_runtime_retries_only_the_newest_receiver_sample() {
        let mut bridge = RuntimeTrackingBridge::default();
        let mut runtime = MockRuntime::default();
        let session = SessionId::new(1);
        bridge.begin(&mut runtime);
        runtime.set_busy(true);
        bridge.poll(session, Some(latest(1, 1, true)), &mut runtime);
        bridge.poll(session, Some(latest(2, 1, true)), &mut runtime);
        runtime.set_busy(false);
        bridge.poll(session, Some(latest(2, 1, true)), &mut runtime);
        bridge.poll(session, Some(latest(2, 1, true)), &mut runtime);
        assert_eq!(runtime.latest().unwrap().sequence, 2);
        assert_eq!(bridge.report().busy, 2);
        assert_eq!(bridge.report().submitted, 1);
        bridge.end(&mut runtime);
        assert!(!runtime.report().tracking_retained);
    }
}
