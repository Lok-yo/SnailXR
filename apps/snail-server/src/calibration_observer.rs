//! Bounded observation only: never chooses a PC anchor or activates calibration.

use snail_core::{PoseSample, ReferenceSpaceGeneration, SessionId, TimestampNs};
use snail_local_ipc::SystemMonotonicClock;
use snail_runtime::{
    CalibrationError, CalibrationPolicy, RuntimeTracking, TrackingSink, TrackingSubmit,
};

/// Historical diagnostic, not an installable calibration or a live pose.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CalibrationCandidateSummary {
    pub session_id: SessionId,
    pub sequence: u32,
    pub generation: ReferenceSpaceGeneration,
    pub head_in_quest_space: PoseSample,
    pub observed_time_headset: TimestampNs,
    pub pose_time_headset: TimestampNs,
    pub target_display_time_headset: TimestampNs,
    pub received_at_pc: TimestampNs,
    pub observed_at_pc: TimestampNs,
    pub pose_time_pc: TimestampNs,
    pub target_display_time_pc: TimestampNs,
    pub mapping_revision: u64,
    pub mapping_uncertainty_ns: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct CalibrationObservationReport {
    pub mapped_updates_observed: u64,
    pub usable_anchor_candidates: u64,
    pub rejected_candidates: u64,
    pub untracked_head: u64,
    pub invalid_pose: u64,
    pub unsafe_clock_or_time: u64,
    pub malformed_tracking: u64,
    pub stale_samples: u64,
    pub future_samples: u64,
    pub uncertain_clock: u64,
    pub display_time_mismatches: u64,
    pub other_rejections: u64,
    pub pc_clock_failures: u64,
    pub clears: u64,
    pub generation_changes: u64,
    pub session_changes: u64,
    pub mapping_revision_changes: u64,
    pub maximum_mapping_uncertainty_ns: u64,
    pub maximum_admitted_mapping_uncertainty_ns: u64,
    /// Slot occupancy, not a claim of freshness or physical calibration.
    pub candidate_slot_retained: bool,
    pub last_rejection: Option<CalibrationError>,
    pub last_candidate_historical: Option<CalibrationCandidateSummary>,
}

pub struct CalibrationObserver {
    policy: CalibrationPolicy,
    latest: Option<RuntimeTracking>,
    last_identity: Option<(SessionId, ReferenceSpaceGeneration, u64)>,
    report: CalibrationObservationReport,
}

impl CalibrationObserver {
    pub fn new(policy: CalibrationPolicy) -> Self {
        Self {
            policy,
            latest: None,
            last_identity: None,
            report: CalibrationObservationReport::default(),
        }
    }

    pub fn report(&self) -> CalibrationObservationReport {
        CalibrationObservationReport {
            candidate_slot_retained: self.latest.is_some(),
            ..self.report
        }
    }

    /// Returns the current freshest candidate only; disconnect/expiry clears it.
    pub fn candidate_at(&mut self, now_pc: TimestampNs) -> Option<RuntimeTracking> {
        let latest = self.latest?;
        if self.policy.check_source_anchor(latest, now_pc).is_err() {
            self.latest = None;
            return None;
        }
        Some(latest)
    }

    pub fn observe_at(&mut self, tracking: RuntimeTracking, now_pc: TimestampNs) -> TrackingSubmit {
        self.report.mapped_updates_observed = self.report.mapped_updates_observed.saturating_add(1);
        self.report.maximum_mapping_uncertainty_ns = self
            .report
            .maximum_mapping_uncertainty_ns
            .max(tracking.mapping_uncertainty.as_nanos());
        if let Some((session, generation, mapping_revision)) = self.last_identity {
            self.report.session_changes = self
                .report
                .session_changes
                .saturating_add(u64::from(session != tracking.session_id));
            self.report.generation_changes = self.report.generation_changes.saturating_add(
                u64::from(generation != tracking.reference_space_generation()),
            );
            self.report.mapping_revision_changes = self
                .report
                .mapping_revision_changes
                .saturating_add(u64::from(mapping_revision != tracking.mapping_revision));
        }
        self.last_identity = Some((
            tracking.session_id,
            tracking.reference_space_generation(),
            tracking.mapping_revision,
        ));
        match self.policy.check_source_anchor(tracking, now_pc) {
            Ok(()) => {
                self.latest = Some(tracking);
                self.report.usable_anchor_candidates =
                    self.report.usable_anchor_candidates.saturating_add(1);
                self.report.maximum_admitted_mapping_uncertainty_ns = self
                    .report
                    .maximum_admitted_mapping_uncertainty_ns
                    .max(tracking.mapping_uncertainty.as_nanos());
                self.report.last_candidate_historical = Some(CalibrationCandidateSummary {
                    session_id: tracking.session_id,
                    sequence: tracking.sequence,
                    generation: tracking.reference_space_generation(),
                    head_in_quest_space: tracking.source.head,
                    observed_time_headset: tracking.source.observed_time,
                    pose_time_headset: tracking.source.pose_time,
                    target_display_time_headset: tracking.source.target_display_time,
                    received_at_pc: tracking.received_at_pc,
                    observed_at_pc: tracking.observed_at_pc,
                    pose_time_pc: tracking.pose_time_pc,
                    target_display_time_pc: tracking.target_display_time_pc,
                    mapping_revision: tracking.mapping_revision,
                    mapping_uncertainty_ns: tracking.mapping_uncertainty.as_nanos(),
                });
                self.report.last_rejection = None;
            }
            Err(error) => {
                self.latest = None;
                self.report.rejected_candidates = self.report.rejected_candidates.saturating_add(1);
                self.report.last_rejection = Some(error);
                match error {
                    CalibrationError::InvalidHead => {
                        self.report.untracked_head = self.report.untracked_head.saturating_add(1)
                    }
                    CalibrationError::Transform(_) => {
                        self.report.invalid_pose = self.report.invalid_pose.saturating_add(1)
                    }
                    error => {
                        self.report.unsafe_clock_or_time =
                            self.report.unsafe_clock_or_time.saturating_add(1);
                        let counter = match error {
                            CalibrationError::MalformedTracking => {
                                &mut self.report.malformed_tracking
                            }
                            CalibrationError::StaleSample => &mut self.report.stale_samples,
                            CalibrationError::FutureSample => &mut self.report.future_samples,
                            CalibrationError::UncertainClock => &mut self.report.uncertain_clock,
                            CalibrationError::DisplayTimeMismatch => {
                                &mut self.report.display_time_mismatches
                            }
                            _ => &mut self.report.other_rejections,
                        };
                        *counter = counter.saturating_add(1);
                    }
                }
            }
        }
        // Accepted means processed by the diagnostic, NOT activated in a runtime.
        TrackingSubmit::Accepted
    }
}

impl TrackingSink for CalibrationObserver {
    fn try_submit_tracking(&mut self, tracking: RuntimeTracking) -> TrackingSubmit {
        match SystemMonotonicClock.now() {
            Ok(now) => self.observe_at(tracking, now),
            Err(_) => {
                self.latest = None;
                self.report.pc_clock_failures = self.report.pc_clock_failures.saturating_add(1);
                TrackingSubmit::Unavailable
            }
        }
    }

    fn clear_tracking(&mut self) {
        self.latest = None;
        self.report.clears = self.report.clears.saturating_add(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use snail_core::{
        ClockDomain, DurationNs, Pose, PoseComponentState, PoseValidity, TrackingSnapshot,
    };

    fn sample() -> RuntimeTracking {
        let pc = |n| TimestampNs::new(ClockDomain::Pc, n);
        let h = |n| TimestampNs::new(ClockDomain::Headset, n);
        RuntimeTracking {
            session_id: SessionId::new(1),
            sequence: 1,
            source: TrackingSnapshot {
                observed_time: h(100),
                pose_time: h(110),
                target_display_time: h(110),
                reference_space_generation: ReferenceSpaceGeneration::INITIAL,
                head: PoseSample {
                    pose: Pose::IDENTITY,
                    validity: PoseValidity {
                        position: PoseComponentState::Tracked,
                        orientation: PoseComponentState::Tracked,
                        linear_velocity_valid: false,
                        angular_velocity_valid: false,
                    },
                    predicted: true,
                },
                controllers: [None; 2],
            },
            received_at_pc: pc(1_000),
            observed_at_pc: pc(1_000),
            pose_time_pc: pc(1_010),
            target_display_time_pc: pc(1_010),
            mapping_revision: 1,
            mapping_uncertainty: DurationNs::ZERO,
        }
    }

    #[test]
    fn candidates_keep_raw_provenance_and_do_not_survive_clear_or_expiry() {
        let raw = sample();
        let mut observer = CalibrationObserver::new(CalibrationPolicy::default());
        assert_eq!(
            observer.observe_at(raw, raw.received_at_pc),
            TrackingSubmit::Accepted
        );
        assert_eq!(observer.candidate_at(raw.received_at_pc), Some(raw));
        let report = observer.report();
        assert!(report.candidate_slot_retained);
        let summary = report.last_candidate_historical.unwrap();
        assert_eq!(summary.observed_time_headset, raw.source.observed_time);
        assert_eq!(summary.pose_time_headset, raw.source.pose_time);
        assert_eq!(
            summary.target_display_time_headset,
            raw.source.target_display_time
        );
        assert_eq!(summary.received_at_pc, raw.received_at_pc);
        assert_eq!(summary.observed_at_pc, raw.observed_at_pc);
        assert_eq!(summary.pose_time_pc, raw.pose_time_pc);
        assert_eq!(summary.target_display_time_pc, raw.target_display_time_pc);
        observer.clear_tracking();
        assert!(observer.candidate_at(raw.received_at_pc).is_none());
        assert!(!observer.report().candidate_slot_retained);
        assert!(observer.report().last_candidate_historical.is_some());
        observer.observe_at(raw, raw.received_at_pc);
        assert!(observer
            .candidate_at(TimestampNs::new(ClockDomain::Pc, 51_000_001))
            .is_none());
        assert!(!observer.report().candidate_slot_retained);
    }

    #[test]
    fn invalid_head_and_uncertain_clock_are_observed_but_never_usable_anchors() {
        let mut raw = sample();
        let mut observer = CalibrationObserver::new(CalibrationPolicy::default());
        raw.source.head.validity.position = PoseComponentState::Invalid;
        observer.observe_at(raw, raw.received_at_pc);
        assert!(observer.candidate_at(raw.received_at_pc).is_none());
        assert_eq!(observer.report().untracked_head, 1);
        raw = sample();
        raw.mapping_uncertainty = DurationNs::new(2_000_001);
        observer.observe_at(raw, raw.received_at_pc);
        assert!(observer.candidate_at(raw.received_at_pc).is_none());
        assert_eq!(observer.report().unsafe_clock_or_time, 1);
        assert_eq!(observer.report().uncertain_clock, 1);
        assert_eq!(observer.report().maximum_admitted_mapping_uncertainty_ns, 0);
        assert!(!observer.report().candidate_slot_retained);
        assert_eq!(observer.report().usable_anchor_candidates, 0);
    }

    #[test]
    fn rejection_reasons_are_separate_and_never_retain_an_unsafe_candidate() {
        let pc = |n| TimestampNs::new(ClockDomain::Pc, n);
        let raw = sample();
        let mut malformed = raw;
        malformed.pose_time_pc = pc(1_011);
        let mut future = raw;
        future.received_at_pc = pc(2_001_001);
        let mut uncertain = raw;
        uncertain.mapping_uncertainty = DurationNs::new(2_000_001);
        let mut display_skew = raw;
        display_skew.source.target_display_time =
            TimestampNs::new(ClockDomain::Headset, 40_000_110);
        display_skew.target_display_time_pc = pc(40_001_010);
        let cases = [
            (malformed, pc(1_000), CalibrationError::MalformedTracking),
            (raw, pc(51_001_001), CalibrationError::StaleSample),
            (future, pc(1_000), CalibrationError::FutureSample),
            (uncertain, pc(1_000), CalibrationError::UncertainClock),
            (
                display_skew,
                pc(20_001_010),
                CalibrationError::DisplayTimeMismatch,
            ),
        ];
        let mut observer = CalibrationObserver::new(CalibrationPolicy::default());
        for (tracking, now, error) in cases {
            observer.observe_at(raw, pc(1_000));
            assert!(observer.report().candidate_slot_retained);
            // Diagnostic acceptance is not calibration admission.
            assert_eq!(observer.observe_at(tracking, now), TrackingSubmit::Accepted);
            let report = observer.report();
            assert_eq!(report.last_rejection, Some(error));
            assert!(!report.candidate_slot_retained);
            assert!(observer.candidate_at(now).is_none());
            assert_eq!(
                report.last_candidate_historical.unwrap().pose_time_pc,
                raw.pose_time_pc
            );
        }
        let report = observer.report();
        assert_eq!(report.mapped_updates_observed, 10);
        assert_eq!(report.usable_anchor_candidates, 5);
        assert_eq!(report.rejected_candidates, 5);
        assert_eq!(report.unsafe_clock_or_time, 5);
        assert_eq!(report.malformed_tracking, 1);
        assert_eq!(report.stale_samples, 1);
        assert_eq!(report.future_samples, 1);
        assert_eq!(report.uncertain_clock, 1);
        assert_eq!(report.display_time_mismatches, 1);
        assert_eq!(report.other_rejections, 0);
        assert_eq!(report.maximum_mapping_uncertainty_ns, 2_000_001);
        assert_eq!(report.maximum_admitted_mapping_uncertainty_ns, 0);
    }

    #[test]
    fn rejection_counters_saturate_without_changing_admission() {
        let mut observer = CalibrationObserver::new(CalibrationPolicy::default());
        observer.report.mapped_updates_observed = u64::MAX;
        observer.report.rejected_candidates = u64::MAX;
        observer.report.unsafe_clock_or_time = u64::MAX;
        observer.report.stale_samples = u64::MAX;
        observer.observe_at(sample(), TimestampNs::new(ClockDomain::Pc, 51_001_001));
        let report = observer.report();
        assert_eq!(report.mapped_updates_observed, u64::MAX);
        assert_eq!(report.rejected_candidates, u64::MAX);
        assert_eq!(report.unsafe_clock_or_time, u64::MAX);
        assert_eq!(report.stale_samples, u64::MAX);
        assert_eq!(report.last_rejection, Some(CalibrationError::StaleSample));
        assert!(!report.candidate_slot_retained);
    }
}
