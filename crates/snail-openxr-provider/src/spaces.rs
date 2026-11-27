use super::*;
use snail_core::{Pose, PoseSample};
use snail_runtime::RigidTransform;

pub(super) fn identity_pose(position: [f32; 3]) -> xr::Posef {
    xr::Posef {
        orientation: xr::Quaternionf {
            x: 0.0,
            y: 0.0,
            z: 0.0,
            w: 1.0,
        },
        position: xr::Vector3f {
            x: position[0],
            y: position[1],
            z: position[2],
        },
    }
}
pub(super) fn valid_pose(pose: xr::Posef) -> bool {
    let q = pose.orientation;
    let norm = q.x * q.x + q.y * q.y + q.z * q.z + q.w * q.w;
    [
        pose.position.x,
        pose.position.y,
        pose.position.z,
        q.x,
        q.y,
        q.z,
        q.w,
    ]
    .iter()
    .all(|value| value.is_finite())
        && (norm - 1.0).abs() < 0.001
}
pub(super) fn space(session: &SessionData, handle: xr::Space) -> Result<SpaceData, xr::Result> {
    session
        .spaces
        .iter()
        .flatten()
        .find(|value| value.handle == handle.into_raw())
        .copied()
        .ok_or(xr::Result::ERROR_HANDLE_INVALID)
}
fn origin(
    space: SpaceData,
    head: Option<PoseSample>,
) -> Result<Option<RigidTransform>, xr::Result> {
    let offset = RigidTransform::new(space.offset, Pose::IDENTITY.orientation)
        .map_err(|_| xr::Result::ERROR_POSE_INVALID)?;
    if space.kind == xr::ReferenceSpaceType::VIEW {
        head.map(|head| RigidTransform::from_pose(head.pose)?.compose(offset))
            .transpose()
            .map_err(|_| xr::Result::ERROR_POSE_INVALID)
    } else {
        Ok(Some(offset))
    }
}

fn native_pose(transform: RigidTransform) -> Result<xr::Posef, xr::Result> {
    let pose = transform
        .to_pose()
        .map_err(|_| xr::Result::ERROR_POSE_INVALID)?;
    Ok(xr::Posef {
        position: xr::Vector3f {
            x: pose.position[0],
            y: pose.position[1],
            z: pose.position[2],
        },
        orientation: xr::Quaternionf {
            x: pose.orientation[0],
            y: pose.orientation[1],
            z: pose.orientation[2],
            w: pose.orientation[3],
        },
    })
}

fn location_flags(head: PoseSample) -> xr::SpaceLocationFlags {
    let mut flags = xr::SpaceLocationFlags::EMPTY;
    if head.validity.position.is_valid() {
        flags |= xr::SpaceLocationFlags::POSITION_VALID;
    }
    if head.validity.position.is_tracked() {
        flags |= xr::SpaceLocationFlags::POSITION_TRACKED;
    }
    if head.validity.orientation.is_valid() {
        flags |= xr::SpaceLocationFlags::ORIENTATION_VALID;
    }
    if head.validity.orientation.is_tracked() {
        flags |= xr::SpaceLocationFlags::ORIENTATION_TRACKED;
    }
    flags
}

fn view_flags(head: PoseSample) -> xr::ViewStateFlags {
    let mut flags = xr::ViewStateFlags::EMPTY;
    if head.validity.position.is_valid() {
        flags |= xr::ViewStateFlags::POSITION_VALID;
    }
    if head.validity.position.is_tracked() {
        flags |= xr::ViewStateFlags::POSITION_TRACKED;
    }
    if head.validity.orientation.is_valid() {
        flags |= xr::ViewStateFlags::ORIENTATION_VALID;
    }
    if head.validity.orientation.is_tracked() {
        flags |= xr::ViewStateFlags::ORIENTATION_TRACKED;
    }
    flags
}

pub(super) unsafe extern "system" fn reference_spaces(
    handle: xr::Session,
    capacity: u32,
    count: *mut u32,
    values: *mut xr::ReferenceSpaceType,
) -> xr::Result {
    let mut state = xr_try!(locked());
    xr_try!(state.session(handle));
    // SAFETY: forwarded valid usage array/count storage is checked by enumerate.
    unsafe {
        enumerate(
            &[xr::ReferenceSpaceType::LOCAL, xr::ReferenceSpaceType::VIEW],
            capacity,
            count,
            values,
        )
    }
}

pub(super) unsafe extern "system" fn create_space(
    handle: xr::Session,
    info: *const xr::ReferenceSpaceCreateInfo,
    output: *mut xr::Space,
) -> xr::Result {
    if info.is_null() || output.is_null() {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    // SAFETY: the creation input is initialized/readable during this call.
    let info = unsafe { &*info };
    if info.ty != xr::ReferenceSpaceCreateInfo::TYPE || !info.next.is_null() {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    if !matches!(
        info.reference_space_type,
        xr::ReferenceSpaceType::LOCAL | xr::ReferenceSpaceType::VIEW
    ) {
        return xr::Result::ERROR_REFERENCE_SPACE_UNSUPPORTED;
    }
    if !valid_pose(info.pose_in_reference_space) {
        return xr::Result::ERROR_POSE_INVALID;
    }
    let q = info.pose_in_reference_space.orientation;
    // This explicitly narrow lab provider does not approximate rotated offsets.
    if q.x != 0.0 || q.y != 0.0 || q.z != 0.0 || q.w.abs() != 1.0 {
        return xr::Result::ERROR_FEATURE_UNSUPPORTED;
    }
    let mut state = xr_try!(locked());
    let Some(index) = xr_try!(state.session(handle))
        .spaces
        .iter()
        .position(Option::is_none)
    else {
        return xr::Result::ERROR_LIMIT_REACHED;
    };
    let id = xr_try!(state.handle());
    let p = info.pose_in_reference_space.position;
    let session = xr_try!(state.session(handle));
    let logical_id = session.next_space_id;
    session.next_space_id = xr_try!(logical_id
        .checked_add(1)
        .ok_or(xr::Result::ERROR_LIMIT_REACHED));
    session.spaces[index] = Some(SpaceData {
        handle: id,
        logical_id,
        kind: info.reference_space_type,
        offset: [p.x, p.y, p.z],
    });
    // SAFETY: output is writable handle storage; no native pointer escapes.
    unsafe {
        *output = xr::Space::from_raw(id);
    }
    xr::Result::SUCCESS
}

pub(super) unsafe extern "system" fn destroy_space(handle: xr::Space) -> xr::Result {
    let mut state = xr_try!(locked());
    let Some(session) = state.session.as_mut() else {
        return xr::Result::ERROR_HANDLE_INVALID;
    };
    let Some(index) = session
        .spaces
        .iter()
        .position(|value| value.is_some_and(|value| value.handle == handle.into_raw()))
    else {
        return xr::Result::ERROR_HANDLE_INVALID;
    };
    if session.calibration.target().is_some_and(|target| {
        session.spaces[index].is_some_and(|space| space.logical_id == target.space_id)
    }) {
        session.calibration.revoke();
    }
    session.spaces[index] = None;
    xr::Result::SUCCESS
}

pub(super) unsafe extern "system" fn locate_space(
    handle: xr::Space,
    base: xr::Space,
    time: xr::Time,
    output: *mut xr::SpaceLocation,
) -> xr::Result {
    let mut state = xr_try!(locked());
    let Some(session) = state.session.as_mut() else {
        return xr::Result::ERROR_HANDLE_INVALID;
    };
    let source = xr_try!(space(session, handle));
    let base = xr_try!(space(session, base));
    if time.as_nanos() <= 0 {
        return xr::Result::ERROR_TIME_INVALID;
    }
    if output.is_null() {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    // SAFETY: caller supplies initialized writable location storage.
    let output = unsafe { &mut *output };
    if output.ty != xr::SpaceLocation::TYPE || !output.next.is_null() {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    let view_relative =
        source.kind == xr::ReferenceSpaceType::VIEW || base.kind == xr::ReferenceSpaceType::VIEW;
    let head = if view_relative {
        xr_try!(tracking::head_in_local(session, time))
    } else {
        None
    };
    let source = xr_try!(origin(source, head));
    let base = xr_try!(origin(base, head));
    let (Some(source), Some(base)) = (source, base) else {
        output.location_flags = xr::SpaceLocationFlags::EMPTY;
        output.pose = identity_pose([0.0; 3]);
        return xr::Result::SUCCESS;
    };
    output.location_flags = if view_relative {
        head.map(location_flags)
            .unwrap_or(xr::SpaceLocationFlags::EMPTY)
    } else {
        xr::SpaceLocationFlags::ORIENTATION_VALID
            | xr::SpaceLocationFlags::POSITION_VALID
            | xr::SpaceLocationFlags::ORIENTATION_TRACKED
            | xr::SpaceLocationFlags::POSITION_TRACKED
    };
    let relative = xr_try!(base
        .inverse()
        .and_then(|base| base.compose(source))
        .map_err(|_| xr::Result::ERROR_POSE_INVALID));
    output.pose = xr_try!(native_pose(relative));
    xr::Result::SUCCESS
}

pub(super) unsafe extern "system" fn locate_views(
    handle: xr::Session,
    info: *const xr::ViewLocateInfo,
    output: *mut xr::ViewState,
    capacity: u32,
    count: *mut u32,
    views: *mut xr::View,
) -> xr::Result {
    if info.is_null() || output.is_null() || count.is_null() || capacity > 0 && views.is_null() {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    let mut state = xr_try!(locked());
    let session = xr_try!(state.session(handle));
    session.last_view_tracking = None;
    // SAFETY: initialized locate input and output headers are valid ABI storage.
    let (info, output) = unsafe { (&*info, &mut *output) };
    if info.ty != xr::ViewLocateInfo::TYPE
        || !info.next.is_null()
        || output.ty != xr::ViewState::TYPE
        || !output.next.is_null()
    {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    if info.view_configuration_type != xr::ViewConfigurationType::PRIMARY_STEREO {
        return xr::Result::ERROR_VIEW_CONFIGURATION_TYPE_UNSUPPORTED;
    }
    if info.display_time.as_nanos() <= 0 {
        return xr::Result::ERROR_TIME_INVALID;
    }
    let base_space = xr_try!(space(session, info.space));
    // SAFETY: count is writable even when the caller uses a capacity query.
    unsafe {
        *count = 2;
    }
    let located = xr_try!(tracking::head_with_provenance(session, info.display_time));
    let head = located.map(|(head, _)| head);
    let base = xr_try!(origin(base_space, head));
    output.view_state_flags = head.map(view_flags).unwrap_or(xr::ViewStateFlags::EMPTY);
    if capacity == 0 {
        return xr::Result::SUCCESS;
    }
    if capacity < 2 {
        return xr::Result::ERROR_SIZE_INSUFFICIENT;
    }
    for index in 0..2 {
        // SAFETY: capacity contains both initialized view headers.
        let view = unsafe { &mut *views.add(index) };
        if view.ty != xr::View::TYPE || !view.next.is_null() {
            return xr::Result::ERROR_VALIDATION_FAILURE;
        }
        view.pose = if let (Some(head), Some(base)) = (head, base) {
            let eye = xr_try!(RigidTransform::new(
                [if index == 0 { -0.032 } else { 0.032 }, 0.0, 0.0],
                Pose::IDENTITY.orientation
            )
            .map_err(|_| xr::Result::ERROR_POSE_INVALID));
            let relative = xr_try!(base
                .inverse()
                .and_then(|base| base.compose(RigidTransform::from_pose(head.pose)?))
                .and_then(|head| head.compose(eye))
                .map_err(|_| xr::Result::ERROR_POSE_INVALID));
            xr_try!(native_pose(relative))
        } else {
            identity_pose([0.0; 3])
        };
        view.fov = xr::Fovf {
            angle_left: -0.7,
            angle_right: 0.7,
            angle_up: 0.7,
            angle_down: -0.7,
        };
    }
    if base_space.kind == xr::ReferenceSpaceType::LOCAL
        && head.is_some_and(|h| h.validity.position.is_valid() && h.validity.orientation.is_valid())
    {
        session.last_view_tracking = located.and_then(|(_, tracking)| {
            tracking.map(|sample| (base_space.logical_id, info.display_time.as_nanos(), sample))
        });
    }
    xr::Result::SUCCESS
}
