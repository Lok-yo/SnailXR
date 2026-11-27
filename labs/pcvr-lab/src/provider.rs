//! Controlled application of the real SnailXR-owned provider ABI. Headless CI
//! makes no native GPU call; gpu-check is an explicit local hardware experiment.

use std::ffi::{c_void, CStr};
use std::mem::{size_of, transmute_copy};
use std::process::Command;
use std::ptr;
use std::time::{Duration, Instant};

use ash::{vk, vk::Handle as VkHandle};
use openxr_sys::{self as xr, Handle};
use snail_core::{ClockDomain, FrameId};
use snail_gpu::{
    encode_finite_avc, rgba_stereo_to_nv12, verify_finite_avc_decode, CapturedEye, EncoderFrame,
    GpuDevice, HardwareAvcBackend,
};

fn expect(result: xr::Result, required: xr::Result) -> Result<(), String> {
    if result == required {
        Ok(())
    } else {
        Err(format!("OpenXR result {result:?}, expected {required:?}"))
    }
}

mod calibration;
mod calibration_ipc;
mod live;
pub use live::{run as run_live, scene_check};

pub fn run_calibration() -> Result<(), String> {
    calibration::run()
}
pub fn run_calibration_ipc() -> Result<(), String> {
    calibration_ipc::run()
}
pub fn run_calibration_fixture(socket: &str) -> Result<(), String> {
    calibration_ipc::fixture(socket)
}
fn success(result: xr::Result) -> Result<(), String> {
    expect(result, xr::Result::SUCCESS)
}
fn check(condition: bool, message: &str) -> Result<(), String> {
    if condition {
        Ok(())
    } else {
        Err(message.into())
    }
}
fn identity() -> xr::Posef {
    xr::Posef {
        orientation: xr::Quaternionf {
            x: 0.0,
            y: 0.0,
            z: 0.0,
            w: 1.0,
        },
        position: xr::Vector3f {
            x: 0.0,
            y: 0.0,
            z: 0.0,
        },
    }
}

fn negotiate() -> Result<xr::pfn::GetInstanceProcAddr, String> {
    let mut loader = xr::NegotiateLoaderInfo {
        struct_type: xr::LoaderInterfaceStructs::LOADER_INFO,
        struct_version: xr::LOADER_INFO_STRUCT_VERSION as u32,
        struct_size: size_of::<xr::NegotiateLoaderInfo>(),
        min_interface_version: 2,
        max_interface_version: 2,
        min_api_version: xr::Version::new(1, 0, 0),
        max_api_version: xr::Version::new(1, 0, 34),
    };
    let mut request = xr::NegotiateRuntimeRequest {
        struct_type: xr::LoaderInterfaceStructs::RUNTIME_REQUEST,
        struct_version: xr::RUNTIME_INFO_STRUCT_VERSION as u32,
        struct_size: size_of::<xr::NegotiateRuntimeRequest>(),
        runtime_interface_version: 0,
        runtime_api_version: xr::Version::new(0, 0, 0),
        get_instance_proc_addr: None,
    };
    // SAFETY: correctly sized negotiation storage; first request deliberately
    // advertises an unsupported interface to verify fail-closed negotiation.
    expect(
        unsafe { snail_openxr_provider::xrNegotiateLoaderRuntimeInterface(&loader, &mut request) },
        xr::Result::ERROR_INITIALIZATION_FAILED,
    )?;
    check(
        request.get_instance_proc_addr.is_none(),
        "failed negotiation published a callback",
    )?;
    loader.min_interface_version = 1;
    loader.max_interface_version = 1;
    // SAFETY: supported loader request and writable runtime response.
    success(unsafe {
        snail_openxr_provider::xrNegotiateLoaderRuntimeInterface(&loader, &mut request)
    })?;
    check(
        request.runtime_interface_version == 1,
        "runtime interface mismatch",
    )?;
    request
        .get_instance_proc_addr
        .ok_or("missing provider GIPA".into())
}

fn resolve<T: Copy>(
    gipa: xr::pfn::GetInstanceProcAddr,
    instance: xr::Instance,
    name: &CStr,
) -> Result<T, String> {
    let mut value = None;
    // SAFETY: live negotiated function, caller-owned output and NUL command name.
    success(unsafe { gipa(instance, name.as_ptr(), &mut value) })?;
    let value = value.ok_or("no command callback")?;
    check(
        size_of::<T>() == size_of::<xr::pfn::VoidFunction>(),
        "incorrect ABI pointer size",
    )?;
    // SAFETY: every internal call site pairs T with its Khronos command name.
    Ok(unsafe { transmute_copy(&value) })
}

struct Application {
    gipa: xr::pfn::GetInstanceProcAddr,
    instance: xr::Instance,
    session: xr::Session,
    space: xr::Space,
}
impl Application {
    fn new(gpu: Option<&GpuDevice>) -> Result<Self, String> {
        let gipa = negotiate()?;
        Self::with_gipa(gipa, gpu)
    }

    fn with_gipa(
        gipa: xr::pfn::GetInstanceProcAddr,
        gpu: Option<&GpuDevice>,
    ) -> Result<Self, String> {
        let create: xr::pfn::CreateInstance =
            resolve(gipa, xr::Instance::NULL, c"xrCreateInstance")?;
        let names = [
            if gpu.is_some() {
                xr::KHR_VULKAN_ENABLE_EXTENSION_NAME.as_ptr().cast()
            } else {
                xr::MND_HEADLESS_EXTENSION_NAME.as_ptr().cast()
            },
            xr::KHR_CONVERT_TIMESPEC_TIME_EXTENSION_NAME.as_ptr().cast(),
        ];
        let mut info = xr::InstanceCreateInfo {
            ty: xr::InstanceCreateInfo::TYPE,
            next: ptr::null(),
            create_flags: xr::InstanceCreateFlags::EMPTY,
            application_info: xr::ApplicationInfo {
                application_name: [0; xr::MAX_APPLICATION_NAME_SIZE],
                application_version: 1,
                engine_name: [0; xr::MAX_ENGINE_NAME_SIZE],
                engine_version: 1,
                api_version: xr::Version::new(1, 0, 34),
            },
            enabled_api_layer_count: 0,
            enabled_api_layer_names: ptr::null(),
            enabled_extension_count: names.len() as u32,
            enabled_extension_names: names.as_ptr(),
        };
        for (target, byte) in info
            .application_info
            .application_name
            .iter_mut()
            .zip(b"SnailXR pcvr-lab\0")
        {
            *target = *byte as std::ffi::c_char;
        }
        let mut app = Self {
            gipa,
            instance: xr::Instance::NULL,
            session: xr::Session::NULL,
            space: xr::Space::NULL,
        };
        // SAFETY: extension-name storage lives during creation; output belongs to app.
        success(unsafe { create(&info, &mut app.instance) })?;
        let get_system: xr::pfn::GetSystem = app.command(c"xrGetSystem")?;
        let mut system = xr::SystemId::NULL;
        let info = xr::SystemGetInfo {
            ty: xr::SystemGetInfo::TYPE,
            next: ptr::null(),
            form_factor: xr::FormFactor::HEAD_MOUNTED_DISPLAY,
        };
        // SAFETY: initialized request + output under the live app instance.
        success(unsafe { get_system(app.instance, &info, &mut system) })?;
        check(
            system != xr::SystemId::NULL,
            "provider has no independent system",
        )?;
        let create_session: xr::pfn::CreateSession = app.command(c"xrCreateSession")?;
        let mut info = xr::SessionCreateInfo {
            ty: xr::SessionCreateInfo::TYPE,
            next: ptr::null(),
            create_flags: xr::SessionCreateFlags::EMPTY,
            system_id: system,
        };
        if let Some(gpu) = gpu {
            let requirements: xr::pfn::GetVulkanGraphicsRequirementsKHR =
                app.command(c"xrGetVulkanGraphicsRequirementsKHR")?;
            let device: xr::pfn::GetVulkanGraphicsDeviceKHR =
                app.command(c"xrGetVulkanGraphicsDeviceKHR")?;
            let mut required = xr::GraphicsRequirementsVulkanKHR {
                ty: xr::GraphicsRequirementsVulkanKHR::TYPE,
                next: ptr::null_mut(),
                min_api_version_supported: xr::Version::new(0, 0, 0),
                max_api_version_supported: xr::Version::new(0, 0, 0),
            };
            let mut physical = ptr::null();
            // SAFETY: native GPU remains live beyond app destruction; output owned here.
            success(unsafe {
                device(
                    app.instance,
                    system,
                    gpu.instance_handle().as_raw() as xr::platform::VkInstance,
                    &mut physical,
                )
            })?;
            check(
                physical as u64 == gpu.physical_handle().as_raw(),
                "provider/app hardware selection differs",
            )?;
            let binding = xr::GraphicsBindingVulkanKHR {
                ty: xr::GraphicsBindingVulkanKHR::TYPE,
                next: ptr::null(),
                instance: gpu.instance_handle().as_raw() as xr::platform::VkInstance,
                physical_device: physical,
                device: gpu.device_handle().as_raw() as xr::platform::VkDevice,
                queue_family_index: gpu.queue_family(),
                queue_index: 0,
            };
            info.next = (&binding as *const xr::GraphicsBindingVulkanKHR).cast::<c_void>();
            // SAFETY: live native binding; deliberate ordering failure is validated
            // before the provider allocates or borrows any device resources.
            expect(
                unsafe { create_session(app.instance, &info, &mut app.session) },
                xr::Result::ERROR_GRAPHICS_REQUIREMENTS_CALL_MISSING,
            )?;
            // SAFETY: graphics requirements output header/storage is initialized.
            success(unsafe { requirements(app.instance, system, &mut required) })?;
            // SAFETY: app keeps compatible handles/queue alive and serializes graphics.
            success(unsafe { create_session(app.instance, &info, &mut app.session) })?;
        } else {
            // SAFETY: XR_MND_headless explicitly permits an absent graphics binding.
            success(unsafe { create_session(app.instance, &info, &mut app.session) })?;
        }
        let events = app.events()?;
        check(
            events == [xr::SessionState::IDLE, xr::SessionState::READY],
            "bad create lifecycle",
        )?;
        app.space = app.new_space(xr::ReferenceSpaceType::LOCAL)?;
        Ok(app)
    }

    fn command<T: Copy>(&self, name: &CStr) -> Result<T, String> {
        resolve(self.gipa, self.instance, name)
    }

    fn events(&self) -> Result<Vec<xr::SessionState>, String> {
        let poll: xr::pfn::PollEvent = self.command(c"xrPollEvent")?;
        let mut events = Vec::new();
        for _ in 0..17 {
            let mut value = xr::EventDataBuffer {
                ty: xr::EventDataBuffer::TYPE,
                next: ptr::null(),
                varying: [0; 4000],
            };
            // SAFETY: buffer has standard initialized header, size and event alignment.
            let result = unsafe { poll(self.instance, &mut value) };
            if result == xr::Result::EVENT_UNAVAILABLE {
                return Ok(events);
            }
            success(result)?;
            check(
                value.ty == xr::EventDataSessionStateChanged::TYPE,
                "unexpected event",
            )?;
            // SAFETY: checked tag and buffer capacity/alignment identify this concrete event.
            let event = unsafe {
                &*(&value as *const xr::EventDataBuffer).cast::<xr::EventDataSessionStateChanged>()
            };
            check(
                event.session == self.session && event.time.as_nanos() > 0,
                "event provenance mismatch",
            )?;
            events.push(event.state);
        }
        Err("event queue exceeded fixed capacity".into())
    }

    fn new_space(&self, kind: xr::ReferenceSpaceType) -> Result<xr::Space, String> {
        self.new_space_at(kind, [0.0; 3])
    }

    fn new_space_at(
        &self,
        kind: xr::ReferenceSpaceType,
        offset: [f32; 3],
    ) -> Result<xr::Space, String> {
        let create: xr::pfn::CreateReferenceSpace = self.command(c"xrCreateReferenceSpace")?;
        let mut pose = identity();
        pose.position = xr::Vector3f {
            x: offset[0],
            y: offset[1],
            z: offset[2],
        };
        let info = xr::ReferenceSpaceCreateInfo {
            ty: xr::ReferenceSpaceCreateInfo::TYPE,
            next: ptr::null(),
            reference_space_type: kind,
            pose_in_reference_space: pose,
        };
        let mut handle = xr::Space::NULL;
        // SAFETY: initialized creation info and caller-owned handle output.
        success(unsafe { create(self.session, &info, &mut handle) })?;
        Ok(handle)
    }

    fn begin(&self, headless: bool) -> Result<(), String> {
        let begin: xr::pfn::BeginSession = self.command(c"xrBeginSession")?;
        let info = xr::SessionBeginInfo {
            ty: xr::SessionBeginInfo::TYPE,
            next: ptr::null(),
            primary_view_configuration_type: if headless {
                xr::ViewConfigurationType::from_raw(0)
            } else {
                xr::ViewConfigurationType::PRIMARY_STEREO
            },
        };
        // SAFETY: headless deliberately uses ignored view type; graphical uses stereo.
        success(unsafe { begin(self.session, &info) })?;
        check(
            self.events()?
                == [
                    xr::SessionState::SYNCHRONIZED,
                    xr::SessionState::VISIBLE,
                    xr::SessionState::FOCUSED,
                ],
            "bad begin lifecycle",
        )
    }

    fn frame(&self) -> Result<xr::FrameState, String> {
        let wait: xr::pfn::WaitFrame = self.command(c"xrWaitFrame")?;
        let begin: xr::pfn::BeginFrame = self.command(c"xrBeginFrame")?;
        let mut frame = xr::FrameState {
            ty: xr::FrameState::TYPE,
            next: ptr::null_mut(),
            predicted_display_time: xr::Time::from_nanos(0),
            predicted_display_period: xr::Duration::from_nanos(0),
            should_render: xr::FALSE,
        };
        // SAFETY: live begun session, initialized output, legal optional-null inputs.
        success(unsafe { wait(self.session, ptr::null(), &mut frame) })?;
        // SAFETY: same-thread frame order Wait→Begin; optional-null input is legal.
        success(unsafe { begin(self.session, ptr::null()) })?;
        Ok(frame)
    }

    fn views(&self, time: xr::Time) -> Result<[xr::View; 2], String> {
        let (flags, views) = self.views_in(self.space, time)?;
        check(
            flags.contains(
                xr::ViewStateFlags::POSITION_VALID | xr::ViewStateFlags::ORIENTATION_VALID,
            ) && (views[1].pose.position.x - views[0].pose.position.x - 0.064).abs() < 0.0001,
            "synthetic stereo spacing/validity changed",
        )?;
        Ok(views)
    }

    fn views_in(
        &self,
        space: xr::Space,
        time: xr::Time,
    ) -> Result<(xr::ViewStateFlags, [xr::View; 2]), String> {
        let locate: xr::pfn::LocateViews = self.command(c"xrLocateViews")?;
        let info = xr::ViewLocateInfo {
            ty: xr::ViewLocateInfo::TYPE,
            next: ptr::null(),
            view_configuration_type: xr::ViewConfigurationType::PRIMARY_STEREO,
            display_time: time,
            space,
        };
        let mut state = xr::ViewState {
            ty: xr::ViewState::TYPE,
            next: ptr::null_mut(),
            view_state_flags: xr::ViewStateFlags::EMPTY,
        };
        let mut views = [xr::View {
            ty: xr::View::TYPE,
            next: ptr::null_mut(),
            pose: identity(),
            fov: xr::Fovf::default(),
        }; 2];
        let mut count = 0;
        // SAFETY: fixed two-element typed view storage and initialized view-state header.
        success(unsafe {
            locate(
                self.session,
                &info,
                &mut state,
                2,
                &mut count,
                views.as_mut_ptr(),
            )
        })?;
        check(count == 2, "stereo view count changed")?;
        Ok((state.view_state_flags, views))
    }

    fn stop(&self) -> Result<(), String> {
        let request: xr::pfn::RequestExitSession = self.command(c"xrRequestExitSession")?;
        let end: xr::pfn::EndSession = self.command(c"xrEndSession")?;
        // SAFETY: live running session, synchronized lab thread requests exit once.
        success(unsafe { request(self.session) })?;
        check(
            self.events()?
                == [
                    xr::SessionState::VISIBLE,
                    xr::SessionState::SYNCHRONIZED,
                    xr::SessionState::STOPPING,
                ],
            "bad exit lifecycle",
        )?;
        // SAFETY: the STOPPING event precedes xrEndSession.
        success(unsafe { end(self.session) })?;
        check(
            self.events()? == [xr::SessionState::IDLE],
            "bad end lifecycle",
        )
    }
}

/// Explicit child-process manifest selection; never changes the user's active
/// OpenXR runtime or environment of any other application.
pub fn run_loader() -> Result<(), String> {
    let manifest = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../crates/snail-openxr-provider/snailxr_runtime.json")
        .canonicalize()
        .map_err(|error| error.to_string())?;
    let status = Command::new(std::env::current_exe().map_err(|error| error.to_string())?)
        .arg("loader-child")
        .env("XR_RUNTIME_JSON", &manifest)
        .env("XR_ENABLE_API_LAYERS", "")
        .env("XR_DISABLE_IMPLICIT_API_LAYERS", "1")
        .status()
        .map_err(|error| error.to_string())?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("Khronos loader experiment failed: {status}"))
    }
}

pub fn run_loader_child() -> Result<(), String> {
    let expected = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../crates/snail-openxr-provider/snailxr_runtime.json")
        .canonicalize()
        .map_err(|error| error.to_string())?;
    let selected = std::env::var_os("XR_RUNTIME_JSON")
        .ok_or("internal loader-child requires the explicit own runtime manifest")?;
    check(
        std::path::Path::new(&selected)
            .canonicalize()
            .map_err(|error| error.to_string())?
            == expected,
        "loader-child refuses to open the system or another runtime",
    )?;
    struct Library(*mut c_void);
    impl Drop for Library {
        fn drop(&mut self) {
            // SAFETY: library was opened below and outlives all callbacks/apps.
            unsafe {
                libc::dlclose(self.0);
            }
        }
    }
    // SAFETY: explicit standard loader soname, no global symbol interposition.
    let library = Library(unsafe {
        libc::dlopen(
            c"libopenxr_loader.so.1".as_ptr(),
            libc::RTLD_NOW | libc::RTLD_LOCAL,
        )
    });
    if library.0.is_null() {
        return Err("installed Khronos OpenXR loader unavailable".into());
    }
    // SAFETY: this standard loader exports the Khronos GIPA symbol. Retain its
    // handle until the Application and every callback have been dropped.
    let symbol = unsafe { libc::dlsym(library.0, c"xrGetInstanceProcAddr".as_ptr()) };
    if symbol.is_null() {
        return Err("Khronos loader has no GIPA".into());
    }
    // SAFETY: dlsym result for this exact command matches Khronos's function ABI.
    let gipa: xr::pfn::GetInstanceProcAddr = unsafe { std::mem::transmute(symbol) };
    let app = Application::with_gipa(gipa, None)?;
    app.begin(true)?;
    let frame = app.frame()?;
    let end: xr::pfn::EndFrame = app.command(c"xrEndFrame")?;
    let info = xr::FrameEndInfo {
        ty: xr::FrameEndInfo::TYPE,
        next: ptr::null(),
        display_time: frame.predicted_display_time,
        environment_blend_mode: xr::EnvironmentBlendMode::OPAQUE,
        layer_count: 0,
        layers: ptr::null(),
    };
    // SAFETY: initialized ordered headless frame, zero layers, selected own provider.
    success(unsafe { end(app.session, &info) })?;
    app.stop()?;
    println!("LOADER_CHECK passed: installed Khronos loader → explicit SnailXR manifest/cdylib → headless session/frame; no global runtime switch, GPU, Quest or conformance claim");
    Ok(())
}
impl Drop for Application {
    fn drop(&mut self) {
        if self.instance != xr::Instance::NULL {
            if let Ok(destroy) = self.command::<xr::pfn::DestroyInstance>(c"xrDestroyInstance") {
                // SAFETY: provider instance is live; all app-local submissions
                // have been quiesced. Cascading teardown includes owned children.
                let _ = unsafe { destroy(self.instance) };
            }
        }
    }
}

pub fn run_headless() -> Result<(), String> {
    let app = Application::new(None)?;
    let mut ignored = None;
    // SAFETY: check unsupported graphics extension before any native loader call.
    expect(
        unsafe {
            (app.gipa)(
                app.instance,
                c"xrGetVulkanGraphicsRequirementsKHR".as_ptr(),
                &mut ignored,
            )
        },
        xr::Result::ERROR_FUNCTION_UNSUPPORTED,
    )?;
    check(ignored.is_none(), "disabled extension returned a function")?;
    let formats: xr::pfn::EnumerateSwapchainFormats =
        app.command(c"xrEnumerateSwapchainFormats")?;
    let mut count = 99;
    // SAFETY: legal count-only query. MND headless requires zero formats, SUCCESS.
    success(unsafe { formats(app.session, 0, &mut count, ptr::null_mut()) })?;
    check(count == 0, "headless incorrectly offered swapchains")?;
    let begin_frame: xr::pfn::BeginFrame = app.command(c"xrBeginFrame")?;
    // SAFETY: deliberate not-running case with valid handles/optional-null input.
    expect(
        unsafe { begin_frame(app.session, ptr::null()) },
        xr::Result::ERROR_SESSION_NOT_RUNNING,
    )?;
    app.begin(true)?;
    // SAFETY: intentional order violation is checked before frame state changes.
    expect(
        unsafe { begin_frame(app.session, ptr::null()) },
        xr::Result::ERROR_CALL_ORDER_INVALID,
    )?;
    let end: xr::pfn::EndFrame = app.command(c"xrEndFrame")?;
    let mut previous = 0;
    for _ in 0..3 {
        let frame = app.frame()?;
        check(
            frame.should_render == xr::FALSE
                && frame.predicted_display_time.as_nanos() > previous
                && frame.predicted_display_period.as_nanos() == 11_111_111,
            "bad headless timing",
        )?;
        let views = app.views(frame.predicted_display_time)?;
        check(
            views[0].pose.position.y == 1.6,
            "synthetic origin silently calibrated",
        )?;
        let convert: xr::pfn::ConvertTimeToTimespecTimeKHR =
            app.command(c"xrConvertTimeToTimespecTimeKHR")?;
        let back: xr::pfn::ConvertTimespecTimeToTimeKHR =
            app.command(c"xrConvertTimespecTimeToTimeKHR")?;
        let mut ts = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        let mut restored = xr::Time::from_nanos(0);
        // SAFETY: conversion uses this provider's advertised absolute CLOCK_MONOTONIC.
        success(unsafe { convert(app.instance, frame.predicted_display_time, &mut ts) })?;
        // SAFETY: normalized timespec was returned above; output is writable.
        success(unsafe { back(app.instance, &ts, &mut restored) })?;
        check(
            restored == frame.predicted_display_time,
            "host clock roundtrip differs",
        )?;
        ts.tv_nsec = 1_000_000_000;
        // SAFETY: deliberate invalid normalized range, with valid input/output storage.
        expect(
            unsafe { back(app.instance, &ts, &mut restored) },
            xr::Result::ERROR_TIME_INVALID,
        )?;
        let info = xr::FrameEndInfo {
            ty: xr::FrameEndInfo::TYPE,
            next: ptr::null(),
            display_time: frame.predicted_display_time,
            environment_blend_mode: xr::EnvironmentBlendMode::OPAQUE,
            layer_count: 0,
            layers: ptr::null(),
        };
        // SAFETY: ordered begun frame, zero layers agrees with shouldRender=false.
        success(unsafe { end(app.session, &info) })?;
        // SAFETY: deliberate duplicate end validates transaction/order protection.
        expect(
            unsafe { end(app.session, &info) },
            xr::Result::ERROR_CALL_ORDER_INVALID,
        )?;
        previous = frame.predicted_display_time.as_nanos();
    }
    app.stop()?;
    let report = snail_openxr_provider::report().map_err(|result| format!("report: {result:?}"))?;
    check(
        report.frames_ended == 3 && report.captured_eyes == 0,
        "headless secretly performed capture",
    )?;
    let mut allocated = [xr::Space::NULL; 7];
    for target in &mut allocated {
        *target = app.new_space(xr::ReferenceSpaceType::VIEW)?;
    }
    check(
        app.new_space(xr::ReferenceSpaceType::VIEW).is_err(),
        "reference-space cap silently grew",
    )?;
    let destroy: xr::pfn::DestroySpace = app.command(c"xrDestroySpace")?;
    // SAFETY: a live allocated space is destroyed once under the lab's ownership.
    success(unsafe { destroy(allocated[0]) })?;
    let replacement = app.new_space(xr::ReferenceSpaceType::VIEW)?;
    check(
        replacement != allocated[0],
        "space ID reused without a generation",
    )?;
    // SAFETY: deliberately stale handle must be rejected, not applied to replacement.
    expect(
        unsafe { destroy(allocated[0]) },
        xr::Result::ERROR_HANDLE_INVALID,
    )?;
    let stale_session = app.session;
    let gipa = app.gipa;
    drop(app);
    let app = Application::new(None)?;
    check(
        app.session != stale_session,
        "handle generation aliased a destroyed session",
    )?;
    let begin_frame: xr::pfn::BeginFrame = resolve(gipa, app.instance, c"xrBeginFrame")?;
    // SAFETY: intentionally stale opaque handle must fail without dereference.
    expect(
        unsafe { begin_frame(stale_session, ptr::null()) },
        xr::Result::ERROR_HANDLE_INVALID,
    )?;
    println!("PROVIDER_CHECK passed: own synthetic system, negotiation, headless lifecycle, stereo, CLOCK_MONOTONIC conversion, frame order, fixed space cap, stale handles; no GPU/Quest/runtime switch");
    Ok(())
}

fn take_pair(id: FrameId, colors: [[f32; 4]; 2]) -> Result<EncoderFrame, String> {
    let started = Instant::now();
    let mut eyes: [Option<CapturedEye>; 2] = [None, None];
    while eyes.iter().any(Option::is_none) {
        if started.elapsed() > Duration::from_secs(2) {
            return Err("bounded capture consumer deadline expired".into());
        }
        if let Some(eye) = snail_openxr_provider::take_capture()? {
            let index = eye.eye as usize;
            check(
                index < 2 && eye.frame_id == id && eye.source_time.domain() == ClockDomain::Pc,
                "capture frame/eye/clock provenance mismatch",
            )?;
            check(
                eye.width == 64
                    && eye.height == 64
                    && eye.rgba.len() == 64 * 64 * 4
                    && eyes[index].is_none(),
                "capture length or eye duplication",
            )?;
            let expected = colors[index].map(|value| (value * 255.0).round() as u8);
            check(
                eye.rgba.as_chunks::<4>().0.iter().all(|pixel| {
                    pixel
                        .iter()
                        .zip(expected)
                        .all(|(actual, expected)| actual.abs_diff(expected) <= 1)
                }),
                "GPU readback did not preserve application's eye pixels",
            )?;
            eyes[index] = Some(eye);
        } else {
            std::thread::sleep(Duration::from_millis(1));
        }
    }
    let [Some(left), Some(right)] = eyes else {
        return Err("incomplete stereo capture".into());
    };
    check(
        left.source_time == right.source_time,
        "stereo pair source clock split",
    )?;
    let nv12 =
        rgba_stereo_to_nv12(&left.rgba, &right.rgba, 64, 64).map_err(|error| error.to_string())?;
    Ok(EncoderFrame {
        frame_id: id,
        source_time: left.source_time,
        nv12,
    })
}

pub fn run_gpu(backend: HardwareAvcBackend) -> Result<(), String> {
    // GPU is created first and drops last, including every error return.
    let gpu = GpuDevice::create_lab().map_err(|error| error.to_string())?;
    let app = Application::new(Some(&gpu))?;
    let create: xr::pfn::CreateSwapchain = app.command(c"xrCreateSwapchain")?;
    let enumerate: xr::pfn::EnumerateSwapchainImages =
        app.command(c"xrEnumerateSwapchainImages")?;
    let acquire: xr::pfn::AcquireSwapchainImage = app.command(c"xrAcquireSwapchainImage")?;
    let wait: xr::pfn::WaitSwapchainImage = app.command(c"xrWaitSwapchainImage")?;
    let release: xr::pfn::ReleaseSwapchainImage = app.command(c"xrReleaseSwapchainImage")?;
    let end: xr::pfn::EndFrame = app.command(c"xrEndFrame")?;
    let destroy: xr::pfn::DestroySwapchain = app.command(c"xrDestroySwapchain")?;
    let info = xr::SwapchainCreateInfo {
        ty: xr::SwapchainCreateInfo::TYPE,
        next: ptr::null(),
        create_flags: xr::SwapchainCreateFlags::EMPTY,
        usage_flags: xr::SwapchainUsageFlags::COLOR_ATTACHMENT
            | xr::SwapchainUsageFlags::TRANSFER_DST,
        format: vk::Format::R8G8B8A8_UNORM.as_raw() as i64,
        sample_count: 1,
        width: 64,
        height: 64,
        face_count: 1,
        array_size: 2,
        mip_count: 1,
    };
    let mut swapchain = xr::Swapchain::NULL;
    // SAFETY: initialized description is in the provider's narrow supported profile.
    success(unsafe { create(app.session, &info, &mut swapchain) })?;
    let mut count = 0;
    let mut images = [xr::SwapchainImageVulkanKHR {
        ty: xr::SwapchainImageVulkanKHR::TYPE,
        next: ptr::null_mut(),
        image: 0,
    }; 3];
    // SAFETY: capacity/stride match initialized Vulkan image output structures.
    success(unsafe { enumerate(swapchain, 3, &mut count, images.as_mut_ptr().cast()) })?;
    check(
        count == 3 && images.iter().all(|image| image.image != 0),
        "no provider-owned images",
    )?;
    app.begin(false)?;
    let mut frames = Vec::with_capacity(6);
    let mut held = None;
    for pass in 0..7 {
        let frame = app.frame()?;
        check(
            frame.should_render == xr::TRUE,
            "graphical provider refused rendering",
        )?;
        let views = app.views(frame.predicted_display_time)?;
        let value = 1.0 - pass as f32 * 0.1;
        let colors = [[value, 0.0, 0.0, 1.0], [0.0, 0.0, value, 1.0]];
        let mut index = u32::MAX;
        // SAFETY: live swapchain; Acquire leases one available, non-GPU-busy source.
        success(unsafe { acquire(swapchain, ptr::null(), &mut index) })?;
        if pass == 0 {
            // SAFETY: deliberate release-before-wait verifies lease ordering.
            expect(
                unsafe { release(swapchain, ptr::null()) },
                xr::Result::ERROR_CALL_ORDER_INVALID,
            )?;
        }
        let wait_info = xr::SwapchainImageWaitInfo {
            ty: xr::SwapchainImageWaitInfo::TYPE,
            next: ptr::null(),
            timeout: xr::Duration::from_nanos(0),
        };
        // SAFETY: the selected source is immediately ready; Wait does no queue work.
        success(unsafe { wait(swapchain, &wait_info) })?;
        let image = images
            .get(index as usize)
            .ok_or("acquired index exceeds enumerated image count")?;
        // SAFETY: this app holds the acquired/waited image, correct dimensions,
        // RGBA transfer usage/layout; all queue work is serialized on this thread.
        unsafe { gpu.paint_lab_swapchain(vk::Image::from_raw(image.image), &colors) }
            .map_err(|error| error.to_string())?;
        // SAFETY: painter restored layout and waited its rendering fence before release.
        success(unsafe { release(swapchain, ptr::null()) })?;
        let projection_views =
            std::array::from_fn::<_, 2, _>(|eye| xr::CompositionLayerProjectionView {
                ty: xr::CompositionLayerProjectionView::TYPE,
                next: ptr::null(),
                pose: views[eye].pose,
                fov: views[eye].fov,
                sub_image: xr::SwapchainSubImage {
                    swapchain,
                    image_rect: xr::Rect2Di {
                        offset: xr::Offset2Di { x: 0, y: 0 },
                        extent: xr::Extent2Di {
                            width: 64,
                            height: 64,
                        },
                    },
                    image_array_index: eye as u32,
                },
            });
        let projection = xr::CompositionLayerProjection {
            ty: xr::CompositionLayerProjection::TYPE,
            next: ptr::null(),
            layer_flags: xr::CompositionLayerFlags::EMPTY,
            space: app.space,
            view_count: 2,
            views: projection_views.as_ptr(),
        };
        let layers = [(&projection as *const xr::CompositionLayerProjection)
            .cast::<xr::CompositionLayerBaseHeader>()];
        let info = xr::FrameEndInfo {
            ty: xr::FrameEndInfo::TYPE,
            next: ptr::null(),
            display_time: frame.predicted_display_time,
            environment_blend_mode: xr::EnvironmentBlendMode::OPAQUE,
            layer_count: 1,
            layers: layers.as_ptr(),
        };
        if pass == 0 {
            let mut bad_views = projection_views;
            bad_views[1].sub_image.image_array_index = 2;
            let bad_projection = xr::CompositionLayerProjection {
                views: bad_views.as_ptr(),
                ..projection
            };
            let bad_layers = [(&bad_projection as *const xr::CompositionLayerProjection)
                .cast::<xr::CompositionLayerBaseHeader>()];
            let bad_info = xr::FrameEndInfo {
                layers: bad_layers.as_ptr(),
                ..info
            };
            // SAFETY: deliberate invalid index is checked before GPU submission.
            expect(
                unsafe { end(app.session, &bad_info) },
                xr::Result::ERROR_SWAPCHAIN_RECT_INVALID,
            )?;
        }
        // SAFETY: plain stereo projection refers exclusively to released images
        // owned by this provider, under the queue ownership contract.
        success(unsafe { end(app.session, &info) })?;
        let report =
            snail_openxr_provider::report().map_err(|result| format!("report: {result:?}"))?;
        let id = report
            .last_frame_id
            .ok_or("captured frame has no identity")?;
        if pass == 0 {
            held = Some((id, colors));
        } else if pass == 1 {
            // Both slots are intentionally unconsumed, even if fences finished.
            check(
                report.capture_drops == 1 && report.captured_eyes == 2,
                "full capture slots queued/overwrote a new frame",
            )?;
            let (id, colors) = held.take().ok_or("missing first capture")?;
            frames.push(take_pair(id, colors)?);
        } else {
            frames.push(take_pair(id, colors)?);
        }
    }
    let capture =
        snail_openxr_provider::report().map_err(|result| format!("report: {result:?}"))?;
    check(
        capture.frames_ended == 7
            && capture.captured_eyes == 12
            && capture.capture_drops == 1
            && frames.len() == 6,
        "capture report disagrees with real frame lifecycle",
    )?;
    let pool = snail_openxr_provider::capture_report()
        .map_err(|result| format!("pool report: {result:?}"))?
        .ok_or("missing capture accounting")?;
    check(
        pool.submitted == 12
            && pool.completed == 12
            && pool.consumed == 12
            && pool.capacity_drops == 1
            && pool.readback_bytes == 196_608,
        "capture fences/readback ownership did not balance",
    )?;
    // Encoding is deliberately AFTER the XR frame path and readback staging.
    let encoded = encode_finite_avc(backend, 128, 64, &frames, Duration::from_secs(10))?;
    check(
        encoded.access_units.len() == frames.len(),
        "encoder dropped or invented frames",
    )?;
    for (actual, input) in encoded.access_units.iter().zip(&frames) {
        check(
            actual.frame_id == input.frame_id
                && actual.source_time == input.source_time
                && !actual.bytes.is_empty(),
            "encoder lost source identity",
        )?;
    }
    let maximum_decode_difference =
        verify_finite_avc_decode(&encoded, 128, 64, &frames, Duration::from_secs(10))?;
    check(
        maximum_decode_difference <= 8,
        "decoded AVC test pixels exceeded the explicit lossy tolerance",
    )?;
    app.stop()?;
    // SAFETY: all source/capture work completed; no outstanding app image leases.
    success(unsafe { destroy(swapchain) })?;
    println!("GPU_CHECK passed: gpu={:?} provider_frames={} captured_eyes={} stereo_capacity_drops={} encoded_idr_units={} encoder={:?} input_bytes={} encoded_bytes={} finite_batch_ms={:.3} decoded_nv12_max_error={}; explicit Vulkan copy/readback + CPU BT709 NV12 + hardware upload/encode, NOT zero-copy/live-PCVR/frame-encode-latency", gpu.name(), capture.frames_ended, capture.captured_eyes, capture.capture_drops, encoded.access_units.len(), encoded.backend, encoded.input_bytes, encoded.encoded_bytes, encoded.finite_batch_time.as_secs_f64() * 1000.0, maximum_decode_difference);
    Ok(())
}
