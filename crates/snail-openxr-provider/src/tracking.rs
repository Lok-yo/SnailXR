//! Explicit in-process adapter input, not an OpenXR extension or pose IPC.

use super::*;
use snail_core::{Pose, PoseComponentState, PoseSample, PoseValidity, ReferenceSpaceGeneration};
use snail_runtime::{
    AppSpaceBinding, CalibratedTracking, CalibrationError, CalibrationRecord, CalibrationStatus,
    RigidTransform, RuntimeTracking, SourceSpaceBinding,
};

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ProviderTrackingError {
    Runtime(xr::Result),
    Calibration(CalibrationError),
    /// This adapter's Quest LOCAL → translation-only app LOCAL profile must
    /// preserve gravity/up. Generic rigid calibration math is less restrictive.
    UpAxisMismatch,
}

impl From<xr::Result> for ProviderTrackingError {
    fn from(value: xr::Result) -> Self {
        Self::Runtime(value)
    }
}
impl From<CalibrationError> for ProviderTrackingError {
    fn from(value: CalibrationError) -> Self {
        Self::Calibration(value)
    }
}
impl std::fmt::Display for ProviderTrackingError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "provider tracking: {self:?}")
    }
}
impl std::error::Error for ProviderTrackingError {}

/// Session-scoped control capability, obtained before starting the producer.
/// It contains no pose, socket, SDK pointer or portable/wire representation.
/// Retaining it across session destruction cannot invalidate another session.
#[derive(Clone)]
pub struct CalibrationRevocation(Arc<AtomicU64>);

/// Serialized composition-control input owner, as an alternative to the CAL-4
/// socket worker. Apply controls/poses on the app thread OUTSIDE XR callbacks.
/// Claiming disables synthetic fallback before the first correspondence.
pub struct RemoteInputClaim {
    binding: AppSpaceBinding,
    revocation: CalibrationRevocation,
    claim: Arc<AtomicBool>,
    initial_revision: u64,
}

impl RemoteInputClaim {
    pub fn start(session: xr::Session, target: xr::Space) -> Result<Self, xr::Result> {
        let (binding, revocation, claim, initial_revision) = prepare_remote_input(session, target)?;
        Ok(Self {
            binding,
            revocation,
            claim,
            initial_revision,
        })
    }
    pub fn binding(&self) -> AppSpaceBinding {
        self.binding
    }
    pub fn initial_revision(&self) -> u64 {
        self.initial_revision
    }
    pub fn revoke(&self) -> Result<(), xr::Result> {
        self.revocation.revoke()
    }
}

impl Drop for RemoteInputClaim {
    fn drop(&mut self) {
        if self.claim.load(Ordering::Acquire) {
            let _ = self.revocation.revoke();
        }
        self.claim.store(false, Ordering::Release);
    }
}

impl CalibrationRevocation {
    /// Lock-free notification. Callbacks drain it before using a calibrated pose.
    /// Exhaustion permanently disables calibrated input rather than wrapping.
    pub fn revoke(&self) -> Result<(), xr::Result> {
        self.0
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |revision| {
                revision.checked_add(1)
            })
            .map(|_| ())
            .map_err(|_| xr::Result::ERROR_LIMIT_REACHED)
    }
}

/// Obtain once on the control/initialization path, not from a frame callback.
pub fn calibration_revocation_handle(
    session: xr::Session,
) -> Result<CalibrationRevocation, xr::Result> {
    Ok(CalibrationRevocation(
        locked()?.session(session)?.calibration_revocation.clone(),
    ))
}

fn apply_pending_revocation(session: &mut SessionData) {
    let revision = session.calibration_revocation.load(Ordering::Acquire);
    if revision != session.applied_revocation || revision == u64::MAX {
        session.calibration.revoke();
        session.applied_revocation = revision;
    }
}

fn binding(session: &SessionData, target: SpaceData) -> Result<AppSpaceBinding, xr::Result> {
    if target.kind != xr::ReferenceSpaceType::LOCAL {
        return Err(xr::Result::ERROR_REFERENCE_SPACE_UNSUPPORTED);
    }
    Ok(AppSpaceBinding {
        epoch: session.app_epoch,
        space_id: target.logical_id,
        generation: ReferenceSpaceGeneration::INITIAL,
    })
}

/// Initialization-only selection. Absence must not expose a synthetic tracked head.
pub(super) fn prepare_remote_input(
    session: xr::Session,
    target: xr::Space,
) -> Result<(AppSpaceBinding, CalibrationRevocation, Arc<AtomicBool>, u64), xr::Result> {
    let mut state = locked()?;
    let session = state.session(session)?;
    let target = binding(session, space(session, target)?)?;
    if !matches!(
        session.lifecycle,
        xr::SessionState::READY
            | xr::SessionState::SYNCHRONIZED
            | xr::SessionState::VISIBLE
            | xr::SessionState::FOCUSED
    ) {
        return Err(xr::Result::ERROR_SESSION_NOT_RUNNING);
    }
    apply_pending_revocation(session);
    if session.applied_revocation == u64::MAX {
        return Err(xr::Result::ERROR_LIMIT_REACHED);
    }
    if session
        .calibration_worker_claim
        .as_ref()
        .is_some_and(|claim| claim.load(Ordering::Acquire))
    {
        return Err(xr::Result::ERROR_LIMIT_REACHED);
    }
    // A new capability per worker prevents an old stop handle from releasing
    // or invalidating a replacement worker in the same native session.
    let claim = Arc::new(AtomicBool::new(true));
    session.calibration_worker_claim = Some(claim.clone());
    session.calibration.revoke();
    session.remote_input = true;
    Ok((
        target,
        CalibrationRevocation(session.calibration_revocation.clone()),
        claim,
        session.calibration.status().last_installed_revision,
    ))
}

/// Adapter-native handles in, portable logical identity out. IDs are not handles
/// and are never reused inside an epoch. This provider does not recenter LOCAL.
pub fn app_space_binding(
    session: xr::Session,
    target: xr::Space,
) -> Result<AppSpaceBinding, xr::Result> {
    let mut state = locked()?;
    let session = state.session(session)?;
    binding(session, space(session, target)?)
}

/// Explicitly switches this session to calibrated input after successful install.
/// Default synthetic mode is not automatically restored on loss or revocation.
pub fn install_calibration(
    session: xr::Session,
    target: xr::Space,
    record: CalibrationRecord,
) -> Result<(), ProviderTrackingError> {
    let mut state = locked()?;
    let session = state.session(session)?;
    if !matches!(
        session.lifecycle,
        xr::SessionState::READY
            | xr::SessionState::SYNCHRONIZED
            | xr::SessionState::VISIBLE
            | xr::SessionState::FOCUSED
    ) {
        return Err(xr::Result::ERROR_SESSION_NOT_RUNNING.into());
    }
    apply_pending_revocation(session);
    if session.applied_revocation == u64::MAX {
        return Err(xr::Result::ERROR_LIMIT_REACHED.into());
    }
    let target = binding(session, space(session, target)?)?;
    let transform = record
        .transform()
        .to_pose()
        .map_err(CalibrationError::from)?;
    // Both declared LOCAL bases are gravity-aligned and this adapter accepts
    // only translation offsets. Do not "calibrate" away head pitch/roll by
    // tilting the world. A yaw transform has quaternion X/Z equal to zero.
    if transform.orientation[0].abs() > 0.0001 || transform.orientation[2].abs() > 0.0001 {
        return Err(ProviderTrackingError::UpAxisMismatch);
    }
    session.calibration.install(record, target, now()?)?;
    session.remote_input = true;
    Ok(())
}

/// Nonblocking newest-only handoff. Runtime lock contention is returned, not waited.
/// Neither this call nor XR location callbacks open sockets or wait for a sample.
pub fn submit_calibrated_tracking(
    session: xr::Session,
    source: SourceSpaceBinding,
    tracking: RuntimeTracking,
) -> Result<(), ProviderTrackingError> {
    let mut state = locked()?;
    let session = state.session(session)?;
    apply_pending_revocation(session);
    session.calibration.submit(source, tracking, now()?)?;
    Ok(())
}

pub fn calibration_status(session: xr::Session) -> Result<CalibrationStatus, xr::Result> {
    let mut state = locked()?;
    let session = state.session(session)?;
    apply_pending_revocation(session);
    Ok(session.calibration.status())
}

/// Exact raw/calibrated provenance of the last successful LOCAL stereo query.
/// This is historical render metadata, not a fresh input/correspondence promise.
/// The caller must retain it with those pixels and recheck session/generation/deadline.
pub fn last_view_tracking(
    handle: xr::Session,
    base: xr::Space,
    display_time: xr::Time,
) -> Result<Option<CalibratedTracking>, xr::Result> {
    let mut state = locked()?;
    let session = state.session(handle)?;
    let base = space(session, base)?;
    if display_time.as_nanos() <= 0 {
        return Err(xr::Result::ERROR_TIME_INVALID);
    }
    if !session.running {
        return Ok(None);
    }
    Ok(session.last_view_tracking.and_then(|(id, time, sample)| {
        (id == base.logical_id && time == display_time.as_nanos()).then_some(sample)
    }))
}

/// Used by an owning composition root on disconnect, expiry or lost clock mapping.
pub fn revoke_calibration(session: xr::Session) -> Result<(), xr::Result> {
    let mut state = locked()?;
    let session = state.session(session)?;
    CalibrationRevocation(session.calibration_revocation.clone()).revoke()?;
    apply_pending_revocation(session);
    Ok(())
}

pub(super) fn head_in_local(
    session: &mut SessionData,
    time: xr::Time,
) -> Result<Option<PoseSample>, xr::Result> {
    Ok(head_with_provenance(session, time)?.map(|(head, _)| head))
}

pub(super) fn head_with_provenance(
    session: &mut SessionData,
    time: xr::Time,
) -> Result<Option<(PoseSample, Option<CalibratedTracking>)>, xr::Result> {
    apply_pending_revocation(session);
    if !session.remote_input {
        return Ok(Some((
            PoseSample {
                pose: Pose {
                    position: [0.0, 1.6, -0.5],
                    ..Pose::IDENTITY
                },
                validity: PoseValidity {
                    position: PoseComponentState::Tracked,
                    orientation: PoseComponentState::Tracked,
                    linear_velocity_valid: false,
                    angular_velocity_valid: false,
                },
                predicted: false,
            },
            None,
        )));
    }
    if !session.running
        || !matches!(
            session.lifecycle,
            xr::SessionState::SYNCHRONIZED | xr::SessionState::VISIBLE | xr::SessionState::FOCUSED
        )
    {
        return Ok(None);
    }
    let Some(target) = session.calibration.target() else {
        return Ok(None);
    };
    let Some(space) = session
        .spaces
        .iter()
        .flatten()
        .find(|space| space.logical_id == target.space_id)
        .copied()
    else {
        session.calibration.revoke();
        return Ok(None);
    };
    let current_target = binding(session, space)?;
    let display = TimestampNs::new(snail_core::ClockDomain::Pc, time.as_nanos() as u64);
    let Ok(tracking) = session
        .calibration
        .latest_at(current_target, now()?, display)
    else {
        return Ok(None);
    };
    let local_from_app = RigidTransform::new(space.offset, Pose::IDENTITY.orientation)
        .map_err(|_| xr::Result::ERROR_POSE_INVALID)?;
    local_from_app
        .apply_sample(tracking.head_in_app_space)
        .map(|head| Some((head, Some(tracking))))
        .map_err(|_| xr::Result::ERROR_POSE_INVALID)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn control_and_prebound_revocation_have_explicit_nonblocking_semantics() {
        let _guard = locked().expect("isolated provider state");
        assert_eq!(
            revoke_calibration(xr::Session::from_raw(1)),
            Err(xr::Result::ERROR_RUNTIME_FAILURE)
        );
        let token = CalibrationRevocation(Arc::new(AtomicU64::new(0)));
        token
            .revoke()
            .expect("notification is independent of XR lock");
        assert_eq!(token.0.load(Ordering::Acquire), 1);
        token.0.store(u64::MAX, Ordering::Release);
        assert_eq!(token.revoke(), Err(xr::Result::ERROR_LIMIT_REACHED));
        assert_eq!(token.0.load(Ordering::Acquire), u64::MAX);
    }
}
