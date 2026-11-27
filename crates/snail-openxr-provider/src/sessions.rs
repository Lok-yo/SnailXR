use super::*;

pub(super) fn now() -> Result<TimestampNs, xr::Result> {
    SystemMonotonicClock
        .now()
        .map_err(|_| xr::Result::ERROR_RUNTIME_FAILURE)
}

pub(super) unsafe extern "system" fn create_session(
    instance: xr::Instance,
    info: *const xr::SessionCreateInfo,
    output: *mut xr::Session,
) -> xr::Result {
    if info.is_null() || output.is_null() {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    // SAFETY: valid usage provides a readable creation structure.
    let info = unsafe { &*info };
    if info.ty != xr::SessionCreateInfo::TYPE || !info.create_flags.is_empty() {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    // Initialization-only epoch minting. No entropy/file I/O in pose callbacks.
    let epoch = xr_try!(
        snail_local_ipc::ServerEpoch::generate().map_err(|_| xr::Result::ERROR_RUNTIME_FAILURE)
    );
    let mut state = xr_try!(locked());
    xr_try!(system(&state, instance, info.system_id));
    if state.session.is_some() {
        return xr::Result::ERROR_LIMIT_REACHED;
    }
    let data = xr_try!(state.instance(instance));
    let graphics = if info.next.is_null() {
        if !data.headless {
            return xr::Result::ERROR_GRAPHICS_DEVICE_INVALID;
        }
        None
    } else {
        if !data.vulkan {
            return xr::Result::ERROR_GRAPHICS_DEVICE_INVALID;
        }
        if !data.graphics_requirements {
            return xr::Result::ERROR_GRAPHICS_REQUIREMENTS_CALL_MISSING;
        }
        // SAFETY: the input chain starts with an ABI-compatible header. Only one
        // Vulkan binding is accepted; we never follow arbitrary unbounded chains.
        let header = unsafe { &*info.next.cast::<xr::BaseInStructure>() };
        if header.ty != xr::GraphicsBindingVulkanKHR::TYPE {
            return xr::Result::ERROR_GRAPHICS_DEVICE_INVALID;
        }
        // SAFETY: checked Vulkan tag identifies the complete binding, supplied by app.
        let binding = unsafe { &*info.next.cast::<xr::GraphicsBindingVulkanKHR>() };
        if !binding.next.is_null() {
            return xr::Result::ERROR_VALIDATION_FAILURE;
        }
        if data.physical != Some(binding.physical_device as u64) {
            return xr::Result::ERROR_GRAPHICS_DEVICE_INVALID;
        }
        // SAFETY: OpenXR binding valid usage guarantees compatible live app-owned
        // Vulkan handles and synchronization; they outlive session destruction.
        Some(xr_try!(unsafe {
            GpuDevice::borrow_vulkan(
                vk::Instance::from_raw(binding.instance as u64),
                vk::PhysicalDevice::from_raw(binding.physical_device as u64),
                vk::Device::from_raw(binding.device as u64),
                binding.queue_family_index,
                binding.queue_index,
            )
        }
        .map_err(|_| xr::Result::ERROR_GRAPHICS_DEVICE_INVALID)))
    };
    let handle = xr_try!(state.handle());
    xr_try!(state.push_events(handle, &[xr::SessionState::IDLE, xr::SessionState::READY]));
    state.session = Some(SessionData {
        handle,
        app_epoch: u128::from_le_bytes(epoch.as_bytes()),
        next_space_id: 1,
        calibration: CalibrationSlot::new(snail_runtime::CalibrationPolicy::default()),
        calibration_revocation: Arc::new(AtomicU64::new(0)),
        calibration_worker_claim: None,
        applied_revocation: 0,
        remote_input: false,
        last_view_tracking: None,
        lifecycle: xr::SessionState::READY,
        running: false,
        phase: FramePhase::Idle,
        last_prediction: 0,
        graphics,
        spaces: [None; 8],
        swapchains: std::array::from_fn(|_| None),
        capture: None,
    });
    state.report.sessions_created = state.report.sessions_created.saturating_add(1);
    // SAFETY: output points to writable caller-owned handle storage.
    unsafe {
        *output = xr::Session::from_raw(handle);
    }
    xr::Result::SUCCESS
}

pub(super) unsafe extern "system" fn destroy_session(handle: xr::Session) -> xr::Result {
    let mut state = xr_try!(locked());
    xr_try!(state.session(handle));
    state.session = None;
    for event in &mut state.events {
        if event.is_some_and(|(session, _, _)| session == handle.into_raw()) {
            *event = None;
        }
    }
    xr::Result::SUCCESS
}

pub(super) unsafe extern "system" fn begin_session(
    handle: xr::Session,
    info: *const xr::SessionBeginInfo,
) -> xr::Result {
    if info.is_null() {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    // SAFETY: initialized begin-info input is readable for this call.
    let info = unsafe { &*info };
    if info.ty != xr::SessionBeginInfo::TYPE || !info.next.is_null() {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    let mut state = xr_try!(locked());
    let session = xr_try!(state.session(handle));
    if session.running {
        return xr::Result::ERROR_SESSION_RUNNING;
    }
    if session.lifecycle != xr::SessionState::READY {
        return xr::Result::ERROR_SESSION_NOT_READY;
    }
    // XR_MND_headless ignores primaryViewConfigurationType for headless sessions.
    if session.graphics.is_some()
        && info.primary_view_configuration_type != xr::ViewConfigurationType::PRIMARY_STEREO
    {
        return xr::Result::ERROR_VIEW_CONFIGURATION_TYPE_UNSUPPORTED;
    }
    xr_try!(state.push_events(
        handle.into_raw(),
        &[
            xr::SessionState::SYNCHRONIZED,
            xr::SessionState::VISIBLE,
            xr::SessionState::FOCUSED
        ]
    ));
    let session = xr_try!(state.session(handle));
    session.running = true;
    session.lifecycle = xr::SessionState::FOCUSED;
    session.phase = FramePhase::Idle;
    xr::Result::SUCCESS
}

pub(super) unsafe extern "system" fn request_exit(handle: xr::Session) -> xr::Result {
    let mut state = xr_try!(locked());
    let session = xr_try!(state.session(handle));
    if !session.running {
        return xr::Result::ERROR_SESSION_NOT_RUNNING;
    }
    if session.lifecycle == xr::SessionState::STOPPING {
        return xr::Result::SUCCESS;
    }
    xr_try!(state.push_events(
        handle.into_raw(),
        &[
            xr::SessionState::VISIBLE,
            xr::SessionState::SYNCHRONIZED,
            xr::SessionState::STOPPING
        ]
    ));
    xr_try!(state.session(handle)).lifecycle = xr::SessionState::STOPPING;
    xr_try!(state.session(handle)).calibration.revoke();
    xr::Result::SUCCESS
}

pub(super) unsafe extern "system" fn end_session(handle: xr::Session) -> xr::Result {
    let mut state = xr_try!(locked());
    let session = xr_try!(state.session(handle));
    if !session.running {
        return xr::Result::ERROR_SESSION_NOT_RUNNING;
    }
    if session.lifecycle != xr::SessionState::STOPPING {
        return xr::Result::ERROR_SESSION_NOT_STOPPING;
    }
    xr_try!(state.push_events(handle.into_raw(), &[xr::SessionState::IDLE]));
    let session = xr_try!(state.session(handle));
    session.running = false;
    session.lifecycle = xr::SessionState::IDLE;
    session.phase = FramePhase::Idle;
    session.calibration.revoke();
    xr::Result::SUCCESS
}

pub(super) unsafe extern "system" fn poll_event(
    instance: xr::Instance,
    output: *mut xr::EventDataBuffer,
) -> xr::Result {
    let mut state = xr_try!(locked());
    xr_try!(state.instance(instance));
    if output.is_null() {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    // SAFETY: caller supplies a writable event buffer with its initialized header.
    if unsafe { (*output).ty != xr::EventDataBuffer::TYPE || !(*output).next.is_null() } {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    let Some(index) = state.events.iter().position(Option::is_some) else {
        return xr::Result::EVENT_UNAVAILABLE;
    };
    if let Some((session, lifecycle, nanos)) = state.events[index].take() {
        // SAFETY: EventDataBuffer has size/alignment for every base event. Write
        // only the supported concrete event; no pointers to provider storage leak.
        unsafe {
            output.cast::<xr::EventDataSessionStateChanged>().write(
                xr::EventDataSessionStateChanged {
                    ty: xr::EventDataSessionStateChanged::TYPE,
                    next: ptr::null(),
                    session: xr::Session::from_raw(session),
                    state: lifecycle,
                    time: xr::Time::from_nanos(nanos),
                },
            );
        }
        state.events.rotate_left(1);
    }
    xr::Result::SUCCESS
}

pub(super) unsafe extern "system" fn time_to_timespec(
    instance: xr::Instance,
    time: xr::Time,
    output: *mut libc::timespec,
) -> xr::Result {
    let state = xr_try!(locked());
    if !xr_try!(state.instance(instance)).timespec {
        return xr::Result::ERROR_FUNCTION_UNSUPPORTED;
    }
    if output.is_null() {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    let nanos = time.as_nanos();
    if nanos <= 0 {
        return xr::Result::ERROR_TIME_INVALID;
    }
    // SAFETY: writable output follows libc timespec ABI, using CLOCK_MONOTONIC.
    unsafe {
        *output = libc::timespec {
            tv_sec: nanos / 1_000_000_000,
            tv_nsec: nanos % 1_000_000_000,
        };
    }
    xr::Result::SUCCESS
}

pub(super) unsafe extern "system" fn timespec_to_time(
    instance: xr::Instance,
    input: *const libc::timespec,
    output: *mut xr::Time,
) -> xr::Result {
    let state = xr_try!(locked());
    if !xr_try!(state.instance(instance)).timespec {
        return xr::Result::ERROR_FUNCTION_UNSUPPORTED;
    }
    if input.is_null() || output.is_null() {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    // SAFETY: caller provides readable timespec and writable XrTime storage.
    let input = unsafe { &*input };
    if input.tv_sec < 0 || !(0..1_000_000_000).contains(&input.tv_nsec) {
        return xr::Result::ERROR_TIME_INVALID;
    }
    let Some(nanos) = input
        .tv_sec
        .checked_mul(1_000_000_000)
        .and_then(|value| value.checked_add(input.tv_nsec))
        .filter(|value| *value > 0)
    else {
        return xr::Result::ERROR_TIME_INVALID;
    };
    // SAFETY: output pointer was checked and belongs to this caller.
    unsafe {
        *output = xr::Time::from_nanos(nanos);
    }
    xr::Result::SUCCESS
}
