use super::*;

fn vulkan(state: &State, instance: xr::Instance, id: xr::SystemId) -> Result<(), xr::Result> {
    system(state, instance, id)?;
    if state.instance(instance)?.vulkan {
        Ok(())
    } else {
        Err(xr::Result::ERROR_FUNCTION_UNSUPPORTED)
    }
}

pub(super) unsafe extern "system" fn graphics_requirements(
    instance: xr::Instance,
    id: xr::SystemId,
    output: *mut xr::GraphicsRequirementsVulkanKHR,
) -> xr::Result {
    let mut state = xr_try!(locked());
    xr_try!(vulkan(&state, instance, id));
    if output.is_null() {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    // SAFETY: writable, initialized graphics requirements output follows valid usage.
    let output = unsafe { &mut *output };
    if output.ty != xr::GraphicsRequirementsVulkanKHR::TYPE || !output.next.is_null() {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    output.min_api_version_supported = xr::Version::new(1, 1, 0);
    output.max_api_version_supported = xr::Version::new(1, 3, 0);
    if let Some(data) = &mut state.instance {
        data.graphics_requirements = true;
    }
    xr::Result::SUCCESS
}

pub(super) unsafe extern "system" fn graphics_extensions(
    instance: xr::Instance,
    id: xr::SystemId,
    capacity: u32,
    count: *mut u32,
    buffer: *mut c_char,
) -> xr::Result {
    let state = xr_try!(locked());
    xr_try!(vulkan(&state, instance, id));
    // Core Vulkan 1.1 covers this copy-only prototype; no external-memory claims.
    // SAFETY: enumerate checks count/output capacity, including the NUL byte.
    unsafe { enumerate(&[0 as c_char], capacity, count, buffer) }
}

pub(super) unsafe extern "system" fn graphics_device(
    instance: xr::Instance,
    id: xr::SystemId,
    vk_instance: xr::platform::VkInstance,
    output: *mut xr::platform::VkPhysicalDevice,
) -> xr::Result {
    let mut state = xr_try!(locked());
    xr_try!(vulkan(&state, instance, id));
    if vk_instance.is_null() || output.is_null() {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    // SAFETY: keep the dynamically loaded Vulkan library live for these calls.
    let entry =
        xr_try!(unsafe { ash::Entry::load() }.map_err(|_| xr::Result::ERROR_RUNTIME_FAILURE));
    // SAFETY: Khronos binding contract provides a live compatible Vulkan instance.
    let loaded = unsafe {
        ash::Instance::load(
            entry.static_fn(),
            vk::Instance::from_raw(vk_instance as u64),
        )
    };
    let physical =
        xr_try!(snail_gpu::select_hardware(&loaded)
            .map_err(|_| xr::Result::ERROR_GRAPHICS_DEVICE_INVALID));
    if let Some(data) = &mut state.instance {
        data.physical = Some(physical.as_raw());
    }
    // SAFETY: output points to writable native physical-device handle storage.
    unsafe {
        *output = physical.as_raw() as xr::platform::VkPhysicalDevice;
    }
    xr::Result::SUCCESS
}

pub(super) unsafe extern "system" fn swapchain_formats(
    handle: xr::Session,
    capacity: u32,
    count: *mut u32,
    values: *mut i64,
) -> xr::Result {
    let mut state = xr_try!(locked());
    let session = xr_try!(state.session(handle));
    let formats: &[i64] = if session.graphics.is_some() {
        &[vk::Format::R8G8B8A8_UNORM.as_raw() as i64]
    } else {
        &[]
    };
    // SAFETY: forwarded array/count storage is checked by enumerate.
    unsafe { enumerate(formats, capacity, count, values) }
}

pub(super) unsafe extern "system" fn create_swapchain(
    handle: xr::Session,
    info: *const xr::SwapchainCreateInfo,
    output: *mut xr::Swapchain,
) -> xr::Result {
    if info.is_null() || output.is_null() {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    // SAFETY: caller provides initialized readable creation input.
    let info = unsafe { &*info };
    if info.ty != xr::SwapchainCreateInfo::TYPE || !info.next.is_null() {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    if info.format != vk::Format::R8G8B8A8_UNORM.as_raw() as i64 {
        return xr::Result::ERROR_SWAPCHAIN_FORMAT_UNSUPPORTED;
    }
    let usage = xr::SwapchainUsageFlags::COLOR_ATTACHMENT
        | xr::SwapchainUsageFlags::TRANSFER_SRC
        | xr::SwapchainUsageFlags::TRANSFER_DST;
    if !info.create_flags.is_empty()
        || !info
            .usage_flags
            .contains(xr::SwapchainUsageFlags::COLOR_ATTACHMENT)
        || !usage.contains(info.usage_flags)
        || info.sample_count != 1
        || info.mip_count != 1
        || info.face_count != 1
        || !(1..=2).contains(&info.array_size)
        || info.width == 0
        || info.height == 0
        || info.width > 2048
        || info.height > 2048
    {
        return xr::Result::ERROR_FEATURE_UNSUPPORTED;
    }
    let mut state = xr_try!(locked());
    let session = xr_try!(state.session(handle));
    let Some(device) = session.graphics.clone() else {
        return xr::Result::ERROR_FEATURE_UNSUPPORTED;
    };
    let Some(index) = session.swapchains.iter().position(Option::is_none) else {
        return xr::Result::ERROR_LIMIT_REACHED;
    };
    if session.swapchains.iter().flatten().any(|other| {
        other.images[0].width() != info.width || other.images[0].height() != info.height
    }) {
        return xr::Result::ERROR_FEATURE_UNSUPPORTED;
    }
    // All native allocations/initialization are lifecycle work, never EndFrame.
    let images = xr_try!((|| {
        let images = [
            device.create_rgba_image(info.width, info.height, info.array_size)?,
            device.create_rgba_image(info.width, info.height, info.array_size)?,
            device.create_rgba_image(info.width, info.height, info.array_size)?,
        ];
        for image in &images {
            device.initialize_source(
                image,
                &[[0.0, 0.0, 0.0, 1.0]; 2][..info.array_size as usize],
            )?;
        }
        Ok::<_, snail_gpu::GpuError>(images)
    })()
    .map_err(|_| xr::Result::ERROR_RUNTIME_FAILURE));
    if session.capture.is_none() {
        session.capture = Some(Arc::new(Mutex::new(xr_try!(CapturePool::new(
            &device,
            info.width,
            info.height
        )
        .map_err(|_| xr::Result::ERROR_RUNTIME_FAILURE)))));
    }
    let id = xr_try!(state.handle());
    xr_try!(state.session(handle)).swapchains[index] = Some(SwapchainData {
        handle: id,
        images,
        order: ImageOrder::default(),
    });
    // SAFETY: output belongs to caller; ID is not a dereferenceable native pointer.
    unsafe {
        *output = xr::Swapchain::from_raw(id);
    }
    xr::Result::SUCCESS
}

pub(super) fn chain(
    session: &mut SessionData,
    handle: xr::Swapchain,
) -> Result<&mut SwapchainData, xr::Result> {
    session
        .swapchains
        .iter_mut()
        .flatten()
        .find(|chain| chain.handle == handle.into_raw())
        .ok_or(xr::Result::ERROR_HANDLE_INVALID)
}

pub(super) unsafe extern "system" fn destroy_swapchain(handle: xr::Swapchain) -> xr::Result {
    let mut state = xr_try!(locked());
    let Some(session) = state.session.as_mut() else {
        return xr::Result::ERROR_HANDLE_INVALID;
    };
    let Some(index) = session.swapchains.iter().position(|value| {
        value
            .as_ref()
            .is_some_and(|chain| chain.handle == handle.into_raw())
    }) else {
        return xr::Result::ERROR_HANDLE_INVALID;
    };
    if session.swapchains[index]
        .as_ref()
        .is_some_and(|chain| chain.order.has_app_leases())
    {
        return xr::Result::ERROR_CALL_ORDER_INVALID;
    }
    // App rendering can still be in flight even if no capture was submitted.
    // Quiescence is lifecycle work, never an EndFrame/WaitSwapchainImage wait.
    if let Some(graphics) = &session.graphics {
        xr_try!(graphics
            .quiesce_lifecycle()
            .map_err(|_| xr::Result::ERROR_RUNTIME_FAILURE));
    }
    // Capture jobs retain each source allocation until completion/teardown.
    session.swapchains[index] = None;
    if session.swapchains.iter().all(Option::is_none) {
        session.capture = None;
    }
    xr::Result::SUCCESS
}

pub(super) unsafe extern "system" fn swapchain_images(
    handle: xr::Swapchain,
    capacity: u32,
    count: *mut u32,
    output: *mut xr::SwapchainImageBaseHeader,
) -> xr::Result {
    let mut state = xr_try!(locked());
    let Some(session) = state.session.as_mut() else {
        return xr::Result::ERROR_HANDLE_INVALID;
    };
    let chain = xr_try!(chain(session, handle));
    if count.is_null() || capacity > 0 && output.is_null() {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    // SAFETY: count is writable; Vulkan output array has caller-initialized tags.
    unsafe {
        *count = 3;
    }
    if capacity == 0 {
        return xr::Result::SUCCESS;
    }
    if capacity < 3 {
        return xr::Result::ERROR_SIZE_INSUFFICIENT;
    }
    for (index, image) in chain.images.iter().enumerate() {
        // SAFETY: Vulkan binding requires a Vulkan image array, not a base-header
        // stride. Checked tag confirms each complete typed output element.
        let target = unsafe { &mut *output.cast::<xr::SwapchainImageVulkanKHR>().add(index) };
        if target.ty != xr::SwapchainImageVulkanKHR::TYPE || !target.next.is_null() {
            return xr::Result::ERROR_VALIDATION_FAILURE;
        }
        target.image = image.handle().as_raw();
    }
    xr::Result::SUCCESS
}

pub(super) unsafe extern "system" fn acquire_image(
    handle: xr::Swapchain,
    info: *const xr::SwapchainImageAcquireInfo,
    output: *mut u32,
) -> xr::Result {
    if output.is_null() {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    if !info.is_null() {
        // SAFETY: nonnull optional acquire input is readable.
        let info = unsafe { &*info };
        if info.ty != xr::SwapchainImageAcquireInfo::TYPE || !info.next.is_null() {
            return xr::Result::ERROR_VALIDATION_FAILURE;
        }
    }
    let mut state = xr_try!(locked());
    let Some(session) = state.session.as_mut() else {
        return xr::Result::ERROR_HANDLE_INVALID;
    };
    let Some(index) = session.swapchains.iter().position(|value| {
        value
            .as_ref()
            .is_some_and(|chain| chain.handle == handle.into_raw())
    }) else {
        return xr::Result::ERROR_HANDLE_INVALID;
    };
    let (capture, chains) = (&mut session.capture, &mut session.swapchains);
    let Some(chain) = chains[index].as_mut() else {
        return xr::Result::ERROR_HANDLE_INVALID;
    };
    let mut busy = [false; 3];
    if let Some(capture) = capture {
        let mut capture = xr_try!(capture
            .try_lock()
            .map_err(|_| xr::Result::ERROR_LIMIT_REACHED));
        for (index, image) in chain.images.iter().enumerate() {
            busy[index] = xr_try!(capture
                .source_busy(image)
                .map_err(|_| xr::Result::ERROR_RUNTIME_FAILURE));
        }
    }
    let Some(index) = chain.order.acquire(busy) else {
        return xr::Result::ERROR_LIMIT_REACHED;
    };
    // SAFETY: caller's index output is valid; source is not runtime GPU-owned.
    unsafe {
        *output = index as u32;
    }
    xr::Result::SUCCESS
}

pub(super) unsafe extern "system" fn wait_image(
    handle: xr::Swapchain,
    info: *const xr::SwapchainImageWaitInfo,
) -> xr::Result {
    if info.is_null() {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    // SAFETY: caller provides readable wait parameters.
    let info = unsafe { &*info };
    if info.ty != xr::SwapchainImageWaitInfo::TYPE
        || !info.next.is_null()
        || info.timeout.as_nanos() < 0
    {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    let mut state = xr_try!(locked());
    let Some(session) = state.session.as_mut() else {
        return xr::Result::ERROR_HANDLE_INVALID;
    };
    // Acquire exposes only immediately available images; Wait performs no GPU
    // operations, as required by XR_KHR_vulkan_enable.
    if xr_try!(chain(session, handle)).order.wait().is_none() {
        return xr::Result::ERROR_CALL_ORDER_INVALID;
    }
    xr::Result::SUCCESS
}

pub(super) unsafe extern "system" fn release_image(
    handle: xr::Swapchain,
    info: *const xr::SwapchainImageReleaseInfo,
) -> xr::Result {
    if !info.is_null() {
        // SAFETY: nonnull optional release input is readable.
        let info = unsafe { &*info };
        if info.ty != xr::SwapchainImageReleaseInfo::TYPE || !info.next.is_null() {
            return xr::Result::ERROR_VALIDATION_FAILURE;
        }
    }
    let mut state = xr_try!(locked());
    let Some(session) = state.session.as_mut() else {
        return xr::Result::ERROR_HANDLE_INVALID;
    };
    if xr_try!(chain(session, handle)).order.release().is_none() {
        return xr::Result::ERROR_CALL_ORDER_INVALID;
    }
    xr::Result::SUCCESS
}
