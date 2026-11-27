//! Explicit, session-bound Quest → app-space calibration. No I/O or allocation.

use crate::{RigidTransform, RuntimeTracking, TransformError};
use snail_core::{
    ClockDomain, ControllerPoseSample, DurationNs, Pose, PoseSample, ReferenceSpaceGeneration,
    SessionId, TimestampNs,
};

pub const CALIBRATION_RECORD_VERSION: u32 = 1;

/// Logical source identity; the epoch changes on publisher/process replacement.
/// `space_id` identifies the declared Quest base, not a native `XrSpace` handle.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SourceSpaceBinding {
    pub publisher_epoch: u128,
    pub session_id: SessionId,
    pub space_id: u64,
    pub generation: ReferenceSpaceGeneration,
}

impl SourceSpaceBinding {
    pub fn is_well_formed(self) -> bool {
        self.publisher_epoch != 0 && self.session_id.get() != 0 && self.space_id != 0
    }

    fn matches(self, tracking: RuntimeTracking) -> bool {
        self.is_well_formed()
            && self.session_id == tracking.session_id
            && self.generation == tracking.reference_space_generation()
    }
}

/// Logical PC app-space identity, minted by its owning adapter.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AppSpaceBinding {
    pub epoch: u128,
    pub space_id: u64,
    pub generation: ReferenceSpaceGeneration,
}

impl AppSpaceBinding {
    pub fn is_well_formed(self) -> bool {
        self.epoch != 0 && self.space_id != 0
    }
}

/// Caller-declared corresponding pose in the PC app space.
/// This value does not claim an independent physical measurement.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AppAnchor {
    pub binding: AppSpaceBinding,
    pub pose: Pose,
    pub pose_time_pc: TimestampNs,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CalibrationPolicy {
    pub max_sample_age: DurationNs,
    pub max_mapping_uncertainty: DurationNs,
    pub max_future_observation: DurationNs,
    pub max_display_skew: DurationNs,
    pub max_anchor_skew: DurationNs,
}

impl Default for CalibrationPolicy {
    fn default() -> Self {
        Self {
            max_sample_age: DurationNs::new(50_000_000),
            max_mapping_uncertainty: DurationNs::new(2_000_000),
            max_future_observation: DurationNs::new(2_000_000),
            max_display_skew: DurationNs::new(30_000_000),
            max_anchor_skew: DurationNs::new(20_000_000),
        }
    }
}

impl CalibrationPolicy {
    /// Admission for an anchor candidate, without choosing a PC correspondence
    /// or activating a spatial transform. The caller supplies a current PC clock.
    pub fn check_source_anchor(
        self,
        tracking: RuntimeTracking,
        now_pc: TimestampNs,
    ) -> Result<(), CalibrationError> {
        check_tracking_times(tracking, now_pc, tracking.target_display_time_pc, self)?;
        let head = tracking.source.head;
        if !head.validity.position.is_tracked() || !head.validity.orientation.is_tracked() {
            return Err(CalibrationError::InvalidHead);
        }
        RigidTransform::from_pose(head.pose)?;
        Ok(())
    }
}

/// Explicit operator reference: map this head to a declared PC position and
/// forward -Z while retaining its pitch/roll. This is not a floor/height or
/// independently measured physical reference. A vertical gaze has no heading.
pub fn head_reference_pose(head: Pose, position: [f32; 3]) -> Result<Pose, CalibrationError> {
    let head = RigidTransform::from_pose(head)?.to_pose()?;
    let rotation = RigidTransform::new([0.0; 3], head.orientation)?;
    let forward = rotation
        .compose(RigidTransform::new(
            [0.0, 0.0, -1.0],
            Pose::IDENTITY.orientation,
        )?)?
        .to_pose()?
        .position;
    if f64::from(forward[0]).hypot(f64::from(forward[2])) < 0.0001 {
        return Err(CalibrationError::InvalidHead);
    }
    let yaw = (-f64::from(forward[0])).atan2(-f64::from(forward[2]));
    let (sin, cos) = (-yaw * 0.5).sin_cos();
    let heading = RigidTransform::new([0.0; 3], [0.0, sin as f32, 0.0, cos as f32])?;
    let oriented = heading.compose(rotation)?.to_pose()?;
    Ok(RigidTransform::new(position, oriented.orientation)?.to_pose()?)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CalibrationError {
    MalformedTracking,
    SourceChanged,
    TargetChanged,
    InvalidHead,
    Transform(TransformError),
    StaleSample,
    FutureSample,
    UncertainClock,
    DisplayTimeMismatch,
    AnchorTimeMismatch,
    ObsoleteSample,
    ObsoleteRevision,
    NotCalibrated,
}

impl From<TransformError> for CalibrationError {
    fn from(value: TransformError) -> Self {
        Self::Transform(value)
    }
}

impl std::fmt::Display for CalibrationError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "calibration rejected: {self:?}")
    }
}

impl std::error::Error for CalibrationError {}

/// Immutable explicit correspondence. It is not a persistence/wire format,
/// physical approval, or a mapping to another runtime's native clock epoch.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CalibrationRecord {
    version: u32,
    spatial_revision: u64,
    source: SourceSpaceBinding,
    target: AppSpaceBinding,
    app_from_quest: RigidTransform,
    source_anchor: RuntimeTracking,
    target_anchor_time_pc: TimestampNs,
}

impl CalibrationRecord {
    pub fn solve(
        source: SourceSpaceBinding,
        source_anchor: RuntimeTracking,
        target_anchor: AppAnchor,
        spatial_revision: u64,
        now_pc: TimestampNs,
        policy: CalibrationPolicy,
    ) -> Result<Self, CalibrationError> {
        if spatial_revision == 0 {
            return Err(CalibrationError::ObsoleteRevision);
        }
        if !source.matches(source_anchor) {
            return Err(CalibrationError::SourceChanged);
        }
        if !target_anchor.binding.is_well_formed() {
            return Err(CalibrationError::TargetChanged);
        }
        policy.check_source_anchor(source_anchor, now_pc)?;
        check_anchor_time(target_anchor.pose_time_pc, now_pc, policy)?;
        if !within(
            source_anchor.pose_time_pc,
            target_anchor.pose_time_pc,
            source_anchor.mapping_uncertainty,
            policy.max_anchor_skew,
        ) {
            return Err(CalibrationError::AnchorTimeMismatch);
        }
        let head = source_anchor.source.head;
        let quest_anchor = RigidTransform::from_pose(head.pose)?;
        let app_anchor = RigidTransform::from_pose(target_anchor.pose)?;
        Ok(Self {
            version: CALIBRATION_RECORD_VERSION,
            spatial_revision,
            source,
            target: target_anchor.binding,
            app_from_quest: app_anchor.compose(quest_anchor.inverse()?)?,
            source_anchor,
            target_anchor_time_pc: target_anchor.pose_time_pc,
        })
    }

    pub const fn version(self) -> u32 {
        self.version
    }
    pub const fn spatial_revision(self) -> u64 {
        self.spatial_revision
    }
    pub const fn source(self) -> SourceSpaceBinding {
        self.source
    }
    pub const fn target(self) -> AppSpaceBinding {
        self.target
    }
    pub const fn transform(self) -> RigidTransform {
        self.app_from_quest
    }
    pub const fn anchor_mapping_revision(self) -> u64 {
        self.source_anchor.mapping_revision
    }

    fn check_installation(
        self,
        now: TimestampNs,
        policy: CalibrationPolicy,
    ) -> Result<(), CalibrationError> {
        check_tracking_times(
            self.source_anchor,
            now,
            self.source_anchor.target_display_time_pc,
            policy,
        )?;
        check_anchor_time(self.target_anchor_time_pc, now, policy)
    }

    fn apply(self, tracking: RuntimeTracking) -> Result<CalibratedTracking, CalibrationError> {
        let head = tracking.source.head;
        if !head.validity.position.is_valid() || !head.validity.orientation.is_valid() {
            return Err(CalibrationError::InvalidHead);
        }
        let head_in_app_space = self.app_from_quest.apply_sample(head)?;
        let controllers_in_app_space = tracking.source.controllers.map(|controller| {
            controller.and_then(|controller| {
                self.app_from_quest
                    .apply_sample(controller.pose)
                    .ok()
                    .map(|pose| ControllerPoseSample { pose, ..controller })
            })
        });
        Ok(CalibratedTracking {
            original: tracking,
            source: self.source,
            target: self.target,
            spatial_revision: self.spatial_revision,
            head_in_app_space,
            controllers_in_app_space,
        })
    }
}

/// Raw source is retained separately; never relabel it as app-space tracking.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CalibratedTracking {
    pub original: RuntimeTracking,
    pub source: SourceSpaceBinding,
    pub target: AppSpaceBinding,
    pub spatial_revision: u64,
    pub head_in_app_space: PoseSample,
    pub controllers_in_app_space: [Option<ControllerPoseSample>; 2],
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct CalibrationStatus {
    pub last_installed_revision: u64,
    pub active: bool,
    pub sample_retained: bool,
    pub last_rejection: Option<CalibrationError>,
}

/// One calibration and one newest sample, no queue or allocation.
/// Identity changes require explicit rebind; temporal loss only clears the sample.
#[derive(Debug)]
pub struct CalibrationSlot {
    policy: CalibrationPolicy,
    record: Option<CalibrationRecord>,
    latest: Option<CalibratedTracking>,
    last_accepted: Option<(u32, u64, u64)>,
    status: CalibrationStatus,
}

impl CalibrationSlot {
    pub fn new(policy: CalibrationPolicy) -> Self {
        Self {
            policy,
            record: None,
            latest: None,
            last_accepted: None,
            status: CalibrationStatus::default(),
        }
    }

    pub fn status(&self) -> CalibrationStatus {
        CalibrationStatus {
            active: self.record.is_some(),
            sample_retained: self.latest.is_some(),
            ..self.status
        }
    }

    pub fn target(&self) -> Option<AppSpaceBinding> {
        self.record.map(CalibrationRecord::target)
    }

    pub fn install(
        &mut self,
        record: CalibrationRecord,
        target: AppSpaceBinding,
        now: TimestampNs,
    ) -> Result<(), CalibrationError> {
        if record.spatial_revision <= self.status.last_installed_revision {
            return Err(CalibrationError::ObsoleteRevision);
        }
        if record.target != target || !target.is_well_formed() {
            return Err(CalibrationError::TargetChanged);
        }
        record.check_installation(now, self.policy)?;
        self.record = Some(record);
        self.latest = None;
        self.last_accepted = None;
        self.status.last_installed_revision = record.spatial_revision;
        self.status.last_rejection = None;
        Ok(())
    }

    /// Explicit lifecycle/disconnect/recenter invalidation, not a clock revision.
    pub fn revoke(&mut self) {
        self.record = None;
        self.latest = None;
        self.last_accepted = None;
    }

    pub fn submit(
        &mut self,
        source: SourceSpaceBinding,
        tracking: RuntimeTracking,
        now: TimestampNs,
    ) -> Result<(), CalibrationError> {
        let result = self.admit(source, tracking, now);
        if let Err(error) = result {
            if matches!(
                error,
                CalibrationError::SourceChanged | CalibrationError::TargetChanged
            ) {
                self.revoke();
            } else if error != CalibrationError::ObsoleteSample {
                self.latest = None;
            }
            self.status.last_rejection = Some(error);
        }
        result
    }

    fn admit(
        &mut self,
        source: SourceSpaceBinding,
        tracking: RuntimeTracking,
        now: TimestampNs,
    ) -> Result<(), CalibrationError> {
        let record = self.record.ok_or(CalibrationError::NotCalibrated)?;
        if source != record.source || !source.matches(tracking) {
            return Err(CalibrationError::SourceChanged);
        }
        if tracking.mapping_revision < record.anchor_mapping_revision() {
            return Err(CalibrationError::ObsoleteSample);
        }
        if let Some((sequence, observed, clock_revision)) = self.last_accepted {
            let delta = tracking.sequence.wrapping_sub(sequence);
            if delta == 0
                || delta >= (1 << 31)
                || tracking.source.observed_time.as_nanos() < observed
                || tracking.mapping_revision < clock_revision
            {
                return Err(CalibrationError::ObsoleteSample);
            }
        }
        check_tracking_times(tracking, now, tracking.target_display_time_pc, self.policy)?;
        self.latest = Some(record.apply(tracking)?);
        self.last_accepted = Some((
            tracking.sequence,
            tracking.source.observed_time.as_nanos(),
            tracking.mapping_revision,
        ));
        self.status.last_rejection = None;
        Ok(())
    }

    /// Query at a mapped PC display time. No extrapolation or timestamp rewrite.
    pub fn latest_at(
        &mut self,
        target: AppSpaceBinding,
        now: TimestampNs,
        display_time_pc: TimestampNs,
    ) -> Result<CalibratedTracking, CalibrationError> {
        let record = self.record.ok_or(CalibrationError::NotCalibrated)?;
        if target != record.target {
            self.revoke();
            self.status.last_rejection = Some(CalibrationError::TargetChanged);
            return Err(CalibrationError::TargetChanged);
        }
        let latest = self.latest.ok_or(CalibrationError::InvalidHead)?;
        if let Err(error) = check_tracking_times(latest.original, now, display_time_pc, self.policy)
        {
            self.latest = None;
            self.status.last_rejection = Some(error);
            return Err(error);
        }
        Ok(latest)
    }
}

fn within(a: TimestampNs, b: TimestampNs, uncertainty: DurationNs, limit: DurationNs) -> bool {
    a.domain() == ClockDomain::Pc
        && b.domain() == ClockDomain::Pc
        && a.as_nanos()
            .abs_diff(b.as_nanos())
            .checked_add(uncertainty.as_nanos())
            .is_some_and(|span| span <= limit.as_nanos())
}

fn check_age(
    timestamp: TimestampNs,
    now: TimestampNs,
    uncertainty: DurationNs,
    policy: CalibrationPolicy,
) -> Result<(), CalibrationError> {
    if timestamp.domain() != ClockDomain::Pc || now.domain() != ClockDomain::Pc {
        return Err(CalibrationError::MalformedTracking);
    }
    if timestamp.as_nanos() > now.as_nanos() {
        let future = timestamp.as_nanos() - now.as_nanos();
        if future
            .checked_add(uncertainty.as_nanos())
            .is_none_or(|span| span > policy.max_future_observation.as_nanos())
        {
            return Err(CalibrationError::FutureSample);
        }
    }
    let age = now.as_nanos().saturating_sub(timestamp.as_nanos());
    if age
        .checked_add(uncertainty.as_nanos())
        .is_none_or(|span| span > policy.max_sample_age.as_nanos())
    {
        return Err(CalibrationError::StaleSample);
    }
    Ok(())
}

fn check_anchor_time(
    timestamp: TimestampNs,
    now: TimestampNs,
    policy: CalibrationPolicy,
) -> Result<(), CalibrationError> {
    // A located head anchor may be predicted for the next display frame.
    check_age(
        timestamp,
        now,
        DurationNs::ZERO,
        CalibrationPolicy {
            max_future_observation: policy.max_display_skew,
            ..policy
        },
    )
}

fn check_tracking_times(
    tracking: RuntimeTracking,
    now: TimestampNs,
    display: TimestampNs,
    policy: CalibrationPolicy,
) -> Result<(), CalibrationError> {
    if !tracking.is_well_formed()
        || display.domain() != ClockDomain::Pc
        || now.domain() != ClockDomain::Pc
    {
        return Err(CalibrationError::MalformedTracking);
    }
    // The receiver's offset mapping preserves offsets within this sample.
    // Its absolute estimate still comes from the external clock-sync boundary.
    for (raw, mapped) in [
        (tracking.source.pose_time, tracking.pose_time_pc),
        (
            tracking.source.target_display_time,
            tracking.target_display_time_pc,
        ),
    ] {
        if i128::from(raw.as_nanos()) - i128::from(tracking.source.observed_time.as_nanos())
            != i128::from(mapped.as_nanos()) - i128::from(tracking.observed_at_pc.as_nanos())
        {
            return Err(CalibrationError::MalformedTracking);
        }
    }
    if tracking.mapping_uncertainty > policy.max_mapping_uncertainty {
        return Err(CalibrationError::UncertainClock);
    }
    check_age(tracking.received_at_pc, now, DurationNs::ZERO, policy)?;
    check_age(
        tracking.observed_at_pc,
        now,
        tracking.mapping_uncertainty,
        policy,
    )?;
    // Fresh observation alone cannot authorize an arbitrarily distant future
    // evaluation target. This initial profile has no long-horizon predictor.
    let evaluation_policy = CalibrationPolicy {
        max_future_observation: policy.max_display_skew,
        ..policy
    };
    for evaluation in [tracking.pose_time_pc, tracking.target_display_time_pc] {
        check_age(
            evaluation,
            now,
            tracking.mapping_uncertainty,
            evaluation_policy,
        )?;
    }
    if !within(
        tracking.pose_time_pc,
        display,
        tracking.mapping_uncertainty,
        policy.max_display_skew,
    ) || !within(
        tracking.target_display_time_pc,
        display,
        tracking.mapping_uncertainty,
        policy.max_display_skew,
    ) {
        return Err(CalibrationError::DisplayTimeMismatch);
    }
    Ok(())
}

#[cfg(test)]
mod tests;
