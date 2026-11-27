#![doc = include_str!("../README.md")]

use snail_core::{
    ClockDomain, DurationNs, ReferenceSpaceGeneration, SessionId, TimestampNs, TrackingSnapshot,
};

mod calibration;
mod drs;
mod rigid;

pub use calibration::{
    head_reference_pose, AppAnchor, AppSpaceBinding, CalibratedTracking, CalibrationError,
    CalibrationPolicy, CalibrationRecord, CalibrationSlot, CalibrationStatus, SourceSpaceBinding,
    CALIBRATION_RECORD_VERSION,
};
pub use drs::{
    DynamicRenderTargetSink, NoopRenderTargetSink, RenderTargetGeometry, RenderTimingFeedback,
};
pub use rigid::{RigidTransform, TransformError};

/// One receiver-validated tracking update for a PC runtime adapter.
///
/// `source` retains headset-clock provenance. The mapped timestamps are PC
/// clock estimates from one mapping revision; adapters must not reinterpret
/// the raw headset values as native PC runtime timestamps.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RuntimeTracking {
    pub session_id: SessionId,
    pub sequence: u32,
    pub source: TrackingSnapshot,
    pub received_at_pc: TimestampNs,
    pub observed_at_pc: TimestampNs,
    pub pose_time_pc: TimestampNs,
    pub target_display_time_pc: TimestampNs,
    pub mapping_revision: u64,
    pub mapping_uncertainty: DurationNs,
}

impl RuntimeTracking {
    /// Checks the clocks and identity at this boundary without guessing an SDK epoch.
    pub fn is_well_formed(&self) -> bool {
        self.session_id.get() != 0
            && self.mapping_revision != 0
            && self.source.reference_space_generation.get() != 0
            && self.source.observed_time.domain() == ClockDomain::Headset
            && self.source.pose_time.domain() == ClockDomain::Headset
            && self.source.target_display_time.domain() == ClockDomain::Headset
            && [
                self.received_at_pc,
                self.observed_at_pc,
                self.pose_time_pc,
                self.target_display_time_pc,
            ]
            .iter()
            .all(|timestamp| timestamp.domain() == ClockDomain::Pc)
    }

    pub fn reference_space_generation(&self) -> ReferenceSpaceGeneration {
        self.source.reference_space_generation
    }
}

/// Immediate result of a tracking handoff; no method may wait for a frame.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TrackingSubmit {
    Accepted,
    Busy,
    Unavailable,
}

/// Runtime-neutral input boundary. Implementations must return without blocking.
///
/// A producer retains only its newest validated sample and retries after `Busy`.
/// `clear_tracking` invalidates all poses on disconnect, expiry or recenter.
pub trait TrackingSink {
    fn try_submit_tracking(&mut self, tracking: RuntimeTracking) -> TrackingSubmit;
    fn clear_tracking(&mut self);
}

/// Counters for the SDK-free reference sink.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct MockRuntimeReport {
    pub accepted: u64,
    pub busy: u64,
    pub rejected: u64,
    pub clears: u64,
    pub last_sequence: Option<u32>,
    pub last_generation: Option<u32>,
    pub tracking_retained: bool,
}

/// Deterministic in-memory sink used to prove tracking handoff behavior.
#[derive(Debug, Default)]
pub struct MockRuntime {
    latest: Option<RuntimeTracking>,
    busy: bool,
    report: MockRuntimeReport,
}

impl MockRuntime {
    pub fn set_busy(&mut self, busy: bool) {
        self.busy = busy;
    }

    pub fn latest(&self) -> Option<RuntimeTracking> {
        self.latest
    }

    pub fn report(&self) -> MockRuntimeReport {
        MockRuntimeReport {
            tracking_retained: self.latest.is_some(),
            ..self.report
        }
    }
}

impl TrackingSink for MockRuntime {
    fn try_submit_tracking(&mut self, tracking: RuntimeTracking) -> TrackingSubmit {
        if !tracking.is_well_formed() {
            self.report.rejected = self.report.rejected.saturating_add(1);
            return TrackingSubmit::Unavailable;
        }
        if self.busy {
            self.report.busy = self.report.busy.saturating_add(1);
            return TrackingSubmit::Busy;
        }
        self.latest = Some(tracking);
        self.report.accepted = self.report.accepted.saturating_add(1);
        self.report.last_sequence = Some(tracking.sequence);
        self.report.last_generation = Some(tracking.reference_space_generation().get());
        TrackingSubmit::Accepted
    }

    fn clear_tracking(&mut self) {
        self.latest = None;
        self.report.clears = self.report.clears.saturating_add(1);
    }
}
