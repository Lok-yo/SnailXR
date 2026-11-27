use std::time::Duration;

use super::*;

pub(super) unsafe extern "system" fn wait_frame(
    handle: xr::Session,
    info: *const xr::FrameWaitInfo,
    output: *mut xr::FrameState,
) -> xr::Result {
    if output.is_null() {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    if !info.is_null() {
        // SAFETY: nonnull optional wait input points to an initialized structure.
        let info = unsafe { &*info };
        if info.ty != xr::FrameWaitInfo::TYPE || !info.next.is_null() {
            return xr::Result::ERROR_VALIDATION_FAILURE;
        }
    }
    // SAFETY: output storage is valid for this entire synchronous call.
    let output = unsafe { &mut *output };
    if output.ty != xr::FrameState::TYPE || !output.next.is_null() {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    let mut state = xr_try!(locked());
    let session = xr_try!(state.session(handle));
    if !session.running {
        return xr::Result::ERROR_SESSION_NOT_RUNNING;
    }
    if session.phase != FramePhase::Idle {
        return xr::Result::ERROR_CALL_ORDER_INVALID;
    }
    let previous = session.last_prediction;
    let clock = xr_try!(
        i64::try_from(xr_try!(now()).as_nanos()).map_err(|_| xr::Result::ERROR_RUNTIME_FAILURE)
    );
    let delay = previous.saturating_sub(clock).max(0);
    if delay > PERIOD {
        return xr::Result::ERROR_RUNTIME_FAILURE;
    }
    session.phase = FramePhase::Waiting;
    drop(state);
    // WaitFrame is the sole intentional pacer. Neither provider state nor GPU
    // queue mutex is held while sleeping; submission/encoding never waits here.
    if delay > 0 {
        std::thread::sleep(Duration::from_nanos(delay as u64));
    }
    let mut state = xr_try!(locked());
    let session = xr_try!(state.session(handle));
    if !session.running {
        return xr::Result::ERROR_SESSION_NOT_RUNNING;
    }
    if session.phase != FramePhase::Waiting {
        return xr::Result::ERROR_CALL_ORDER_INVALID;
    }
    let clock = xr_try!(
        i64::try_from(xr_try!(now()).as_nanos()).map_err(|_| xr::Result::ERROR_RUNTIME_FAILURE)
    );
    let prediction = xr_try!(clock
        .checked_add(PERIOD)
        .map(|value| value.max(previous.saturating_add(PERIOD)))
        .ok_or(xr::Result::ERROR_RUNTIME_FAILURE));
    session.last_prediction = prediction;
    session.phase = FramePhase::Waited;
    output.predicted_display_time = xr::Time::from_nanos(prediction);
    output.predicted_display_period = xr::Duration::from_nanos(PERIOD);
    output.should_render =
        if session.graphics.is_some() && session.lifecycle == xr::SessionState::FOCUSED {
            xr::TRUE
        } else {
            xr::FALSE
        };
    xr::Result::SUCCESS
}

pub(super) unsafe extern "system" fn begin_frame(
    handle: xr::Session,
    info: *const xr::FrameBeginInfo,
) -> xr::Result {
    if !info.is_null() {
        // SAFETY: nonnull optional begin input points to initialized storage.
        let info = unsafe { &*info };
        if info.ty != xr::FrameBeginInfo::TYPE || !info.next.is_null() {
            return xr::Result::ERROR_VALIDATION_FAILURE;
        }
    }
    let mut state = xr_try!(locked());
    let session = xr_try!(state.session(handle));
    if !session.running {
        return xr::Result::ERROR_SESSION_NOT_RUNNING;
    }
    if session.phase != FramePhase::Waited {
        return xr::Result::ERROR_CALL_ORDER_INVALID;
    }
    session.phase = FramePhase::Begun;
    xr::Result::SUCCESS
}

fn fov_valid(fov: xr::Fovf) -> bool {
    [
        fov.angle_left,
        fov.angle_right,
        fov.angle_up,
        fov.angle_down,
    ]
    .iter()
    .all(|value| value.is_finite() && value.abs() < std::f32::consts::FRAC_PI_2)
        && fov.angle_left < fov.angle_right
        && fov.angle_down < fov.angle_up
}

unsafe fn sources(
    session: &mut SessionData,
    info: &xr::FrameEndInfo,
) -> Result<[(Arc<GpuImage>, u32); 2], xr::Result> {
    if info.layers.is_null() {
        return Err(xr::Result::ERROR_LAYER_INVALID);
    }
    // SAFETY: caller supplies layer_count readable pointers; this prototype
    // accepts exactly one plain projection and never follows extension chains.
    let header = unsafe { *info.layers };
    if header.is_null() {
        return Err(xr::Result::ERROR_LAYER_INVALID);
    }
    // SAFETY: every layer has this common initialized base header.
    let header_value = unsafe { &*header };
    if header_value.ty != xr::CompositionLayerProjection::TYPE
        || !header_value.next.is_null()
        || !header_value.layer_flags.is_empty()
    {
        return Err(xr::Result::ERROR_LAYER_INVALID);
    }
    space(session, header_value.space)?;
    // SAFETY: projection tag identifies the complete layer and its view array.
    let layer = unsafe { &*header.cast::<xr::CompositionLayerProjection>() };
    if layer.view_count != 2 || layer.views.is_null() {
        return Err(xr::Result::ERROR_LAYER_INVALID);
    }
    let mut result: [Option<(Arc<GpuImage>, u32)>; 2] = [None, None];
    for (eye, target) in result.iter_mut().enumerate() {
        // SAFETY: checked stereo count promises two initialized projection views.
        let view = unsafe { &*layer.views.add(eye) };
        if view.ty != xr::CompositionLayerProjectionView::TYPE
            || !view.next.is_null()
            || !valid_pose(view.pose)
            || !fov_valid(view.fov)
        {
            return Err(xr::Result::ERROR_LAYER_INVALID);
        }
        let sub = view.sub_image;
        let chain = chain(session, sub.swapchain)?;
        let index = chain
            .order
            .submitted_image()
            .ok_or(xr::Result::ERROR_CALL_ORDER_INVALID)?;
        let image = &chain.images[index];
        if sub.image_array_index >= image.layers()
            || sub.image_rect.offset.x != 0
            || sub.image_rect.offset.y != 0
            || sub.image_rect.extent.width != image.width() as i32
            || sub.image_rect.extent.height != image.height() as i32
        {
            return Err(xr::Result::ERROR_SWAPCHAIN_RECT_INVALID);
        }
        *target = Some((image.clone(), sub.image_array_index));
    }
    let [Some(left), Some(right)] = result else {
        return Err(xr::Result::ERROR_LAYER_INVALID);
    };
    if Arc::ptr_eq(&left.0, &right.0) && left.1 == right.1 {
        return Err(xr::Result::ERROR_LAYER_INVALID);
    }
    Ok([left, right])
}

pub(super) unsafe extern "system" fn end_frame(
    handle: xr::Session,
    info: *const xr::FrameEndInfo,
) -> xr::Result {
    if info.is_null() {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    // SAFETY: initialized frame-end input remains readable throughout this call.
    let info = unsafe { &*info };
    if info.ty != xr::FrameEndInfo::TYPE || !info.next.is_null() {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    if info.display_time.as_nanos() <= 0 {
        return xr::Result::ERROR_TIME_INVALID;
    }
    if info.environment_blend_mode != xr::EnvironmentBlendMode::OPAQUE {
        return xr::Result::ERROR_ENVIRONMENT_BLEND_MODE_UNSUPPORTED;
    }
    if info.layer_count > 1 {
        return xr::Result::ERROR_LAYER_LIMIT_EXCEEDED;
    }
    let mut state = xr_try!(locked());
    let session = xr_try!(state.session(handle));
    if !session.running {
        return xr::Result::ERROR_SESSION_NOT_RUNNING;
    }
    if session.phase != FramePhase::Begun {
        return xr::Result::ERROR_CALL_ORDER_INVALID;
    }
    if info.layer_count == 0 {
        session.phase = FramePhase::Idle;
        state.report.frames_ended = state.report.frames_ended.saturating_add(1);
        return xr::Result::SUCCESS;
    }
    if session.graphics.is_none() {
        return xr::Result::ERROR_LAYER_INVALID;
    }
    // SAFETY: sources validates the bounded projection metadata under the
    // provider's ownership, after the app released both native images.
    let sources = xr_try!(unsafe { sources(session, info) });
    let frame_id = state.next_frame;
    let next = xr_try!(frame_id
        .get()
        .checked_add(1)
        .ok_or(xr::Result::ERROR_LIMIT_REACHED));
    let source_time = xr_try!(now());
    let session = xr_try!(state.session(handle));
    let Some(capture) = &mut session.capture else {
        return xr::Result::ERROR_RUNTIME_FAILURE;
    };
    let submitted = match capture.try_lock() {
        Ok(mut capture) => capture.submit_stereo(sources, frame_id, source_time),
        Err(std::sync::TryLockError::WouldBlock) => Ok(SubmitResult::WouldBlock),
        Err(_) => Err(snail_gpu::GpuError::Invalid("capture pool poisoned")),
    };
    let captured = match submitted {
        Ok(SubmitResult::Submitted) => 2,
        Ok(SubmitResult::WouldBlock) => 0,
        Err(_) => {
            session.phase = FramePhase::Idle;
            session.running = false;
            return xr::Result::ERROR_SESSION_LOST;
        }
    };
    session.phase = FramePhase::Idle;
    state.next_frame = FrameId::new(next);
    state.report.last_frame_id = Some(frame_id);
    state.report.frames_ended = state.report.frames_ended.saturating_add(1);
    state.report.captured_eyes = state.report.captured_eyes.saturating_add(captured);
    if captured != 2 {
        state.report.capture_drops = state.report.capture_drops.saturating_add(1);
    }
    xr::Result::SUCCESS
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn mirrored_or_nonfinite_fovs_are_rejected() {
        assert!(fov_valid(xr::Fovf {
            angle_left: -0.7,
            angle_right: 0.7,
            angle_up: 0.7,
            angle_down: -0.7
        }));
        assert!(!fov_valid(xr::Fovf {
            angle_left: 0.7,
            angle_right: -0.7,
            angle_up: 0.7,
            angle_down: -0.7
        }));
        assert!(!fov_valid(xr::Fovf {
            angle_left: f32::NAN,
            angle_right: 0.7,
            angle_up: 0.7,
            angle_down: -0.7
        }));
    }
}
