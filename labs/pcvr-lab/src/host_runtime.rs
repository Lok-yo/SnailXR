//! Synthetic downstream runtime exercising the actual layer negotiation/callbacks.

use std::ffi::{c_char, CStr};
use std::fs;
use std::mem::{size_of, transmute_copy};
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use openxr_sys::{self as xr, Handle};
use snail_local_ipc::{ServerEpoch, SystemMonotonicClock};

const TIME_EPOCH_OFFSET: i64 = 9_000_000_000_000;
static NEXT_SPACE: AtomicU64 = AtomicU64::new(100);
static VIEW_COUNT: AtomicU32 = AtomicU32::new(2);
static LOCATE_MODE: AtomicU32 = AtomicU32::new(0);
static CONVERT_MODE: AtomicU32 = AtomicU32::new(0);
static CONVERSION_CALLS: AtomicU64 = AtomicU64::new(0);
static FLAGS_VALID: AtomicBool = AtomicBool::new(true);
static BAD_RIGHT_EYE: AtomicBool = AtomicBool::new(false);
static EVENT: AtomicU32 = AtomicU32::new(0);
static CHANGE_TIME: AtomicI64 = AtomicI64::new(0);
static FORWARDED_EXTENSION_COUNT: AtomicU32 = AtomicU32::new(0);
static EXPECTED_END_INFO: AtomicU64 = AtomicU64::new(0);
static END_FRAME_MODE: AtomicU32 = AtomicU32::new(0);
static CONVERSION_POLL: Mutex<Option<xr::pfn::PollEvent>> = Mutex::new(None);

pub fn run() -> Result<(), String> {
    let directory = PrivateDirectory::new()?;
    let socket = directory.0.join("pose.sock");
    std::env::set_var("SNAILXR_POSE_SOCKET", &socket);
    std::env::set_var("SNAILXR_POSE_PROFILE", "synthetic-v1");

    // The same creation request reaches downstream with zero extensions, and
    // no conversion function may be called when the app did not enable it.
    {
        let app = Application::new(false)?;
        let located = app.locate(
            display_time(10_000_000)?,
            xr::ViewConfigurationType::PRIMARY_STEREO,
            app.space,
        )?;
        assert_native(&located, false)?;
        require(
            FORWARDED_EXTENSION_COUNT.load(Ordering::Relaxed) == 0,
            "layer changed the app's extension request",
        )?;
        require(
            CONVERSION_CALLS.load(Ordering::Relaxed) == 0,
            "conversion was called with a disabled extension",
        )?;
    }

    let mut source = FixtureProcess::start(&socket, 3000)?;
    let app = Application::new(true)?;
    let first = wait_pose(&app, true)?;
    assert_injected(&first, &app)?;
    require(
        FORWARDED_EXTENSION_COUNT.load(Ordering::Relaxed) == 1,
        "app-enabled extension was not preserved",
    )?;
    app.check_projection_submission(&first)?;

    // Each controlled failure runs the real intercept callback, not a copied
    // implementation of its policy. Downstream output must remain untouched.
    let far_target = app.locate(
        display_time(1_000_000_000)?,
        xr::ViewConfigurationType::PRIMARY_STEREO,
        app.space,
    )?;
    assert_native(&far_target, false)?;
    let mono = app.locate(
        display_time(10_000_000)?,
        xr::ViewConfigurationType::PRIMARY_MONO,
        app.space,
    )?;
    assert_native(&mono, false)?;
    for count in [1, 3] {
        VIEW_COUNT.store(count, Ordering::Relaxed);
        let output = app.locate(
            display_time(10_000_000)?,
            xr::ViewConfigurationType::PRIMARY_STEREO,
            app.space,
        )?;
        assert_native(&output, false)?;
    }
    VIEW_COUNT.store(2, Ordering::Relaxed);
    app.check_capacity_query()?;

    FLAGS_VALID.store(false, Ordering::Relaxed);
    assert_native(
        &app.locate(
            display_time(10_000_000)?,
            xr::ViewConfigurationType::PRIMARY_STEREO,
            app.space,
        )?,
        false,
    )?;
    FLAGS_VALID.store(true, Ordering::Relaxed);
    BAD_RIGHT_EYE.store(true, Ordering::Relaxed);
    assert_native(
        &app.locate(
            display_time(10_000_000)?,
            xr::ViewConfigurationType::PRIMARY_STEREO,
            app.space,
        )?,
        true,
    )?;
    BAD_RIGHT_EYE.store(false, Ordering::Relaxed);
    for conversion in [1, 2] {
        CONVERT_MODE.store(conversion, Ordering::Relaxed);
        assert_native(
            &app.locate(
                display_time(10_000_000)?,
                xr::ViewConfigurationType::PRIMARY_STEREO,
                app.space,
            )?,
            false,
        )?;
    }
    CONVERT_MODE.store(0, Ordering::Relaxed);
    // Deliver an unchanged future recenter event after the layer's initial
    // metadata read, from inside the mock conversion hook. The in-flight call
    // must not commit its old metadata; later pre-cutoff calls may inject.
    CHANGE_TIME.store(display_time(100_000_000_000)?.as_nanos(), Ordering::Relaxed);
    CONVERT_MODE.store(3, Ordering::Relaxed);
    assert_native(
        &app.locate(
            display_time(10_000_000)?,
            xr::ViewConfigurationType::PRIMARY_STEREO,
            app.space,
        )?,
        false,
    )?;
    CONVERT_MODE.store(0, Ordering::Relaxed);
    assert_injected(&wait_pose(&app, true)?, &app)?;
    assert_native(
        &app.locate(
            display_time(10_000_000)?,
            xr::ViewConfigurationType::PRIMARY_STEREO,
            xr::Space::from_raw(999),
        )?,
        false,
    )?;
    let offset_space = app.create_space([0.5, 0.0, 0.0])?;
    assert_native(
        &app.locate(
            display_time(10_000_000)?,
            xr::ViewConfigurationType::PRIMARY_STEREO,
            offset_space,
        )?,
        false,
    )?;
    app.destroy_space(offset_space)?;

    LOCATE_MODE.store(1, Ordering::Relaxed);
    let failed = app.locate(
        display_time(10_000_000)?,
        xr::ViewConfigurationType::PRIMARY_STEREO,
        app.space,
    )?;
    require(
        failed.result == xr::Result::ERROR_TIME_INVALID
            && failed.count == 77
            && failed.views[0].pose == identity_pose([42.0, 0.0, 0.0]),
        "downstream error output/result was modified",
    )?;
    LOCATE_MODE.store(2, Ordering::Relaxed);
    let loss_pending = app.locate(
        display_time(10_000_000)?,
        xr::ViewConfigurationType::PRIMARY_STEREO,
        app.space,
    )?;
    require(
        loss_pending.result == xr::Result::SESSION_LOSS_PENDING,
        "downstream positive status was changed",
    )?;
    assert_native(&loss_pending, false)?;
    LOCATE_MODE.store(0, Ordering::Relaxed);

    app.end_session()?;
    assert_native(
        &app.locate(
            display_time(10_000_000)?,
            xr::ViewConfigurationType::PRIMARY_STEREO,
            app.space,
        )?,
        false,
    )?;
    app.begin_session()?;
    app.poll_focus()?;
    assert_injected(&wait_pose(&app, true)?, &app)?;

    source.wait()?;
    require(
        !socket.exists(),
        "the owned service socket was not removed on clean shutdown",
    )?;
    assert_native(&wait_pose(&app, false)?, false)?;

    // A new process has a new server epoch and freshly published timestamps.
    // The worker reconnects; old state is not resurrected as new tracking.
    let mut restarted = FixtureProcess::start(&socket, 1800)?;
    assert_injected(&wait_pose(&app, true)?, &app)?;

    let change = display_time(25_000_000)?;
    CHANGE_TIME.store(change.as_nanos(), Ordering::Relaxed);
    EVENT.store(3, Ordering::Relaxed);
    let event = app.poll_event()?;
    require(
        event.ty == xr::EventDataReferenceSpaceChangePending::TYPE,
        "reference event was consumed or replaced",
    )?;
    // SAFETY: the event type tag and fixed buffer size identify this copied payload.
    let returned = unsafe {
        ptr::read(
            (&event as *const xr::EventDataBuffer)
                .cast::<xr::EventDataReferenceSpaceChangePending>(),
        )
    };
    require(
        returned.change_time == change
            && returned.pose_in_previous_space == identity_pose([0.1, 0.0, 0.0]),
        "reference event payload was modified",
    )?;
    assert_injected(
        &app.locate(
            display_time(5_000_000)?,
            xr::ViewConfigurationType::PRIMARY_STEREO,
            app.space,
        )?,
        &app,
    )?;
    assert_native(
        &app.locate(change, xr::ViewConfigurationType::PRIMARY_STEREO, app.space)?,
        false,
    )?;
    let teardown = Instant::now();
    drop(app);
    require(
        teardown.elapsed() < Duration::from_secs(1),
        "layer worker teardown exceeded its host deadline",
    )?;
    restarted.wait()?;
    println!("HOST_CHECK passed: separate-process IPC, loader negotiation, stereo substitution, FOV/chains/flags, projection metadata forwarding, native fallback, timeout/disconnect, restart epoch, lifecycle, recenter cutoff, bounded teardown; no Quest/runtime/GPU test");
    Ok(())
}

fn require(condition: bool, message: &str) -> Result<(), String> {
    if condition {
        Ok(())
    } else {
        Err(message.into())
    }
}
fn success(result: xr::Result) -> Result<(), String> {
    require(
        result == xr::Result::SUCCESS,
        &format!("unexpected OpenXR result: {result:?}"),
    )
}

fn display_time(lead: u64) -> Result<xr::Time, String> {
    let now = SystemMonotonicClock
        .now()
        .map_err(|error| error.to_string())?
        .as_nanos();
    let time = now
        .checked_add(lead)
        .and_then(|value| i64::try_from(value).ok())
        .and_then(|value| value.checked_add(TIME_EPOCH_OFFSET))
        .ok_or("mock time overflow")?;
    Ok(xr::Time::from_nanos(time))
}

fn identity_pose(position: [f32; 3]) -> xr::Posef {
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

fn runtime_eye(index: usize) -> xr::Posef {
    let mut pose = identity_pose([if index == 0 { -0.032 } else { 0.032 }, 0.0, 0.0]);
    let half_angle: f32 = if index == 0 { -0.02 } else { 0.02 };
    pose.orientation.y = half_angle.sin();
    pose.orientation.w = half_angle.cos();
    if index == 1 && BAD_RIGHT_EYE.load(Ordering::Relaxed) {
        pose.orientation = xr::Quaternionf {
            x: 0.0,
            y: 0.0,
            z: 0.0,
            w: 0.0,
        };
    }
    pose
}

fn runtime_fov() -> xr::Fovf {
    xr::Fovf {
        angle_left: -0.7,
        angle_right: 0.6,
        angle_up: 0.75,
        angle_down: -0.65,
    }
}

struct Located {
    result: xr::Result,
    count: u32,
    state: xr::ViewState,
    views: [xr::View; 4],
}

fn assert_native(output: &Located, bad_right: bool) -> Result<(), String> {
    require(
        output.views[0].pose == runtime_eye(0),
        "left native pose changed on fallback",
    )?;
    if output.count >= 2 {
        let mut right = runtime_eye(1);
        if bad_right {
            right.orientation = xr::Quaternionf {
                x: 0.0,
                y: 0.0,
                z: 0.0,
                w: 0.0,
            };
        }
        require(
            output.views[1].pose == right,
            "right native pose changed on fallback",
        )?;
    }
    require(
        output.views[0].fov == runtime_fov(),
        "runtime FOV changed on fallback",
    )
}

fn assert_injected(output: &Located, app: &Application) -> Result<(), String> {
    let left = output.views[0].pose.position;
    let right = output.views[1].pose.position;
    let center = [
        (left.x + right.x) * 0.5,
        (left.y + right.y) * 0.5,
        (left.z + right.z) * 0.5,
    ];
    for (got, wanted) in center
        .into_iter()
        .zip(snail_server::SYNTHETIC_HEAD_POSITION)
    {
        require(
            (got - wanted).abs() < 1e-5,
            "stereo center does not match the synthetic head",
        )?;
    }
    require(
        ((right.x - left.x) - 0.064).abs() < 1e-5,
        "stereo separation changed",
    )?;
    require(
        output.result == xr::Result::SUCCESS && output.count == 2,
        "downstream success/count changed",
    )?;
    for (index, view) in output.views[..2].iter().enumerate() {
        require(
            view.fov == runtime_fov() && view.next == app.chain.as_ref() as *const _ as *mut _,
            "FOV or per-eye next chain changed",
        )?;
        require(
            view.pose.orientation == runtime_eye(index).orientation,
            "eye cant changed",
        )?;
    }
    require(
        output.state.next == app.chain.as_ref() as *const _ as *mut _
            && output.state.view_state_flags == valid_flags(),
        "view-state chain/flags changed",
    )
}

fn wait_pose(app: &Application, injected: bool) -> Result<Located, String> {
    let started = Instant::now();
    while started.elapsed() < Duration::from_secs(1) {
        let output = app.locate(
            display_time(10_000_000)?,
            xr::ViewConfigurationType::PRIMARY_STEREO,
            app.space,
        )?;
        let is_injected = (output.views[0].pose.position.y - 1.6).abs() < 1e-5;
        if is_injected == injected {
            return Ok(output);
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    Err(format!("timed out waiting for injected={injected}"))
}

struct Application {
    instance: xr::Instance,
    session: xr::Session,
    space: xr::Space,
    gipa: xr::pfn::GetInstanceProcAddr,
    chain: Box<xr::BaseOutStructure>,
}

impl Application {
    fn new(enable_conversion: bool) -> Result<Self, String> {
        NEXT_SPACE.store(100, Ordering::Relaxed);
        let loader = xr::NegotiateLoaderInfo {
            struct_type: xr::LoaderInterfaceStructs::LOADER_INFO,
            struct_version: xr::LOADER_INFO_STRUCT_VERSION as u32,
            struct_size: size_of::<xr::NegotiateLoaderInfo>(),
            min_interface_version: 1,
            max_interface_version: xr::CURRENT_LOADER_API_LAYER_VERSION as u32,
            min_api_version: xr::Version::new(1, 0, 0),
            max_api_version: xr::CURRENT_API_VERSION,
        };
        let mut request = xr::NegotiateApiLayerRequest {
            struct_type: xr::LoaderInterfaceStructs::API_LAYER_REQUEST,
            struct_version: xr::API_LAYER_INFO_STRUCT_VERSION as u32,
            struct_size: size_of::<xr::NegotiateApiLayerRequest>(),
            layer_interface_version: 0,
            layer_api_version: xr::Version::new(0, 0, 0),
            get_instance_proc_addr: None,
            create_api_layer_instance: None,
        };
        // SAFETY: all negotiation structs have initialized headers and valid
        // storage; the single-layer ABI explicitly permits a null layer name.
        success(unsafe {
            snail_openxr_layer::xrNegotiateLoaderApiLayerInterface(
                &loader,
                ptr::null(),
                &mut request,
            )
        })?;
        let gipa = request
            .get_instance_proc_addr
            .ok_or("negotiation returned no gipa")?;
        let create = request
            .create_api_layer_instance
            .ok_or("negotiation returned no create")?;
        let mut next = xr::ApiLayerNextInfo {
            struct_type: xr::LoaderInterfaceStructs::API_LAYER_NEXT_INFO,
            struct_version: xr::API_LAYER_NEXT_INFO_STRUCT_VERSION as u32,
            struct_size: size_of::<xr::ApiLayerNextInfo>(),
            layer_name: [0; xr::MAX_API_LAYER_NAME_SIZE],
            next_get_instance_proc_addr: Some(mock_gipa),
            next_create_api_layer_instance: Some(mock_create_instance),
            next: ptr::null_mut(),
        };
        let layer_info = xr::ApiLayerCreateInfo {
            struct_type: xr::LoaderInterfaceStructs::API_LAYER_CREATE_INFO,
            struct_version: xr::API_LAYER_CREATE_INFO_STRUCT_VERSION as u32,
            struct_size: size_of::<xr::ApiLayerCreateInfo>(),
            loader_instance: ptr::null_mut(),
            settings_file_location: [0; xr::API_LAYER_MAX_SETTINGS_PATH_SIZE],
            next_info: &mut next,
        };
        let extension_name = xr::KHR_CONVERT_TIMESPEC_TIME_EXTENSION_NAME
            .as_ptr()
            .cast::<c_char>();
        let info = xr::InstanceCreateInfo {
            ty: xr::InstanceCreateInfo::TYPE,
            next: ptr::null(),
            create_flags: xr::InstanceCreateFlags::EMPTY,
            application_info: xr::ApplicationInfo {
                application_name: [0; xr::MAX_APPLICATION_NAME_SIZE],
                application_version: 1,
                engine_name: [0; xr::MAX_ENGINE_NAME_SIZE],
                engine_version: 1,
                api_version: xr::CURRENT_API_VERSION,
            },
            enabled_api_layer_count: 0,
            enabled_api_layer_names: ptr::null(),
            enabled_extension_count: u32::from(enable_conversion),
            enabled_extension_names: &extension_name,
        };
        let mut instance = xr::Instance::NULL;
        // SAFETY: the creation and next-layer structs and name pointers remain
        // live for the full call; mock_create_instance initializes the output.
        success(unsafe { create(&info, &layer_info, &mut instance) })?;
        let mut app = Self {
            instance,
            session: xr::Session::NULL,
            space: xr::Space::NULL,
            gipa,
            chain: Box::new(xr::BaseOutStructure {
                ty: xr::StructureType::UNKNOWN,
                next: ptr::null_mut(),
            }),
        };
        let create_session: xr::pfn::CreateSession = app.proc(b"xrCreateSession\0")?;
        let session_info = xr::SessionCreateInfo {
            ty: xr::SessionCreateInfo::TYPE,
            next: ptr::null(),
            create_flags: xr::SessionCreateFlags::EMPTY,
            system_id: xr::SystemId::from_raw(1),
        };
        // SAFETY: session_info is initialized and app owns the output handle storage.
        success(unsafe { create_session(instance, &session_info, &mut app.session) })?;
        app.space = app.create_space([0.0; 3])?;
        *CONVERSION_POLL
            .lock()
            .map_err(|_| "mock poll lock poisoned")? = Some(app.proc(b"xrPollEvent\0")?);
        app.begin_session()?;
        app.poll_focus()?;
        Ok(app)
    }

    fn proc<T: Copy>(&self, name: &'static [u8]) -> Result<T, String> {
        let mut function = None;
        // SAFETY: all call sites pair NUL-terminated command literals with the
        // Khronos function-pointer type matching the command's exact ABI.
        success(unsafe { (self.gipa)(self.instance, name.as_ptr().cast(), &mut function) })?;
        let function = function.ok_or("gipa returned no function")?;
        require(
            size_of::<T>() == size_of::<xr::pfn::VoidFunction>(),
            "function ABI size mismatch",
        )?;
        // SAFETY: matching typed command name and representation size above.
        Ok(unsafe { transmute_copy(&function) })
    }

    fn create_space(&self, offset: [f32; 3]) -> Result<xr::Space, String> {
        let create: xr::pfn::CreateReferenceSpace = self.proc(b"xrCreateReferenceSpace\0")?;
        let info = xr::ReferenceSpaceCreateInfo {
            ty: xr::ReferenceSpaceCreateInfo::TYPE,
            next: ptr::null(),
            reference_space_type: xr::ReferenceSpaceType::LOCAL,
            pose_in_reference_space: identity_pose(offset),
        };
        let mut space = xr::Space::NULL;
        // SAFETY: initialized input, live synthetic session and writable handle output.
        success(unsafe { create(self.session, &info, &mut space) })?;
        Ok(space)
    }

    fn destroy_space(&self, space: xr::Space) -> Result<(), String> {
        let destroy: xr::pfn::DestroySpace = self.proc(b"xrDestroySpace\0")?;
        // SAFETY: this app created the space and does not use it after this call.
        success(unsafe { destroy(space) })
    }

    fn begin_session(&self) -> Result<(), String> {
        let begin: xr::pfn::BeginSession = self.proc(b"xrBeginSession\0")?;
        let info = xr::SessionBeginInfo {
            ty: xr::SessionBeginInfo::TYPE,
            next: ptr::null(),
            primary_view_configuration_type: xr::ViewConfigurationType::PRIMARY_STEREO,
        };
        // SAFETY: valid input and live app-owned synthetic session.
        success(unsafe { begin(self.session, &info) })
    }

    fn end_session(&self) -> Result<(), String> {
        let end: xr::pfn::EndSession = self.proc(b"xrEndSession\0")?;
        // SAFETY: live synthetic session; test runtime supports this transition.
        success(unsafe { end(self.session) })
    }

    fn check_projection_submission(&self, located: &Located) -> Result<(), String> {
        let end: xr::pfn::EndFrame = self.proc(b"xrEndFrame\0")?;
        let eyes = std::array::from_fn::<_, 2, _>(|index| xr::CompositionLayerProjectionView {
            ty: xr::CompositionLayerProjectionView::TYPE,
            next: ptr::null(),
            pose: located.views[index].pose,
            fov: located.views[index].fov,
            sub_image: xr::SwapchainSubImage {
                swapchain: xr::Swapchain::from_raw(60),
                image_array_index: index as u32,
                image_rect: xr::Rect2Di {
                    offset: xr::Offset2Di { x: 0, y: 0 },
                    extent: xr::Extent2Di {
                        width: 1280,
                        height: 1280,
                    },
                },
            },
        });
        let projection = xr::CompositionLayerProjection {
            ty: xr::CompositionLayerProjection::TYPE,
            next: ptr::null(),
            layer_flags: xr::CompositionLayerFlags::EMPTY,
            space: self.space,
            view_count: 2,
            views: eyes.as_ptr(),
        };
        let layers = [(&projection as *const xr::CompositionLayerProjection).cast()];
        let mut info = xr::FrameEndInfo {
            ty: xr::FrameEndInfo::TYPE,
            next: ptr::null(),
            display_time: display_time(10_000_000)?,
            environment_blend_mode: xr::EnvironmentBlendMode::OPAQUE,
            layer_count: 1,
            layers: layers.as_ptr(),
        };
        EXPECTED_END_INFO.store((&info as *const xr::FrameEndInfo) as u64, Ordering::Relaxed);
        // SAFETY: every input pointer remains live during synchronous forwarding.
        success(unsafe { end(self.session, &info) })?;
        END_FRAME_MODE.store(1, Ordering::Relaxed);
        // SAFETY: same initialized input; the layer must preserve positive status.
        let result = unsafe { end(self.session, &info) };
        END_FRAME_MODE.store(0, Ordering::Relaxed);
        require(
            result == xr::Result::SESSION_LOSS_PENDING,
            "xrEndFrame positive result changed",
        )?;
        info.layer_count = 0;
        info.layers = ptr::null();
        // SAFETY: zero layers requires no dereference of layer pointers.
        success(unsafe { end(self.session, &info) })
    }

    fn poll_focus(&self) -> Result<(), String> {
        EVENT.store(1, Ordering::Relaxed);
        self.poll_event().map(|_| ())
    }
    fn poll_event(&self) -> Result<xr::EventDataBuffer, String> {
        let poll: xr::pfn::PollEvent = self.proc(b"xrPollEvent\0")?;
        let mut event = xr::EventDataBuffer {
            ty: xr::EventDataBuffer::TYPE,
            next: ptr::null(),
            varying: [0; 4000],
        };
        // SAFETY: initialized buffer has the Khronos-prescribed event capacity.
        success(unsafe { poll(self.instance, &mut event) })?;
        Ok(event)
    }

    fn locate(
        &self,
        time: xr::Time,
        configuration: xr::ViewConfigurationType,
        space: xr::Space,
    ) -> Result<Located, String> {
        let locate: xr::pfn::LocateViews = self.proc(b"xrLocateViews\0")?;
        let next = self.chain.as_ref() as *const _ as *mut _;
        let mut output = Located {
            result: xr::Result::SUCCESS,
            count: 77,
            state: xr::ViewState {
                ty: xr::ViewState::TYPE,
                next,
                view_state_flags: xr::ViewStateFlags::EMPTY,
            },
            views: [xr::View {
                ty: xr::View::TYPE,
                next,
                pose: identity_pose([42.0, 0.0, 0.0]),
                fov: runtime_fov(),
            }; 4],
        };
        let info = xr::ViewLocateInfo {
            ty: xr::ViewLocateInfo::TYPE,
            next: ptr::null(),
            view_configuration_type: configuration,
            display_time: time,
            space,
        };
        // SAFETY: initialized input/output structures and four writable views;
        // caller keeps every field alive for the synchronous layer call.
        output.result = unsafe {
            locate(
                self.session,
                &info,
                &mut output.state,
                4,
                &mut output.count,
                output.views.as_mut_ptr(),
            )
        };
        Ok(output)
    }

    fn check_capacity_query(&self) -> Result<(), String> {
        let locate: xr::pfn::LocateViews = self.proc(b"xrLocateViews\0")?;
        let info = xr::ViewLocateInfo {
            ty: xr::ViewLocateInfo::TYPE,
            next: ptr::null(),
            view_configuration_type: xr::ViewConfigurationType::PRIMARY_STEREO,
            display_time: display_time(10_000_000)?,
            space: self.space,
        };
        let mut state = xr::ViewState {
            ty: xr::ViewState::TYPE,
            next: ptr::null_mut(),
            view_state_flags: xr::ViewStateFlags::EMPTY,
        };
        let mut count = 0;
        // SAFETY: Khronos permits a null views pointer for the zero-capacity query.
        success(unsafe {
            locate(
                self.session,
                &info,
                &mut state,
                0,
                &mut count,
                ptr::null_mut(),
            )
        })?;
        require(count == 2, "capacity query was changed")
    }
}

impl Drop for Application {
    fn drop(&mut self) {
        if self.session != xr::Session::NULL {
            if let Ok(destroy) = self.proc::<xr::pfn::DestroySession>(b"xrDestroySession\0") {
                // SAFETY: all app callbacks ended; destroying the owned live session.
                let _ = unsafe { destroy(self.session) };
            }
        }
        if let Ok(destroy) = self.proc::<xr::pfn::DestroyInstance>(b"xrDestroyInstance\0") {
            // SAFETY: child sessions and app callbacks have ended before destruction.
            let _ = unsafe { destroy(self.instance) };
        }
    }
}

fn valid_flags() -> xr::ViewStateFlags {
    xr::ViewStateFlags::POSITION_VALID
        | xr::ViewStateFlags::ORIENTATION_VALID
        | xr::ViewStateFlags::POSITION_TRACKED
        | xr::ViewStateFlags::ORIENTATION_TRACKED
}

fn erase<T: Copy>(function: T) -> xr::pfn::VoidFunction {
    assert_eq!(size_of::<T>(), size_of::<xr::pfn::VoidFunction>());
    // SAFETY: each call site uses a generated Khronos ABI function-pointer type.
    unsafe { transmute_copy(&function) }
}

unsafe extern "system" fn mock_gipa(
    _instance: xr::Instance,
    name: *const c_char,
    output: *mut Option<xr::pfn::VoidFunction>,
) -> xr::Result {
    if name.is_null() || output.is_null() {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    // SAFETY: the negotiated layer only calls with valid NUL-terminated names.
    let name = unsafe { CStr::from_ptr(name) }.to_bytes();
    let function = match name {
        b"xrDestroyInstance" => erase(mock_destroy_instance as xr::pfn::DestroyInstance),
        b"xrCreateSession" => erase(mock_create_session as xr::pfn::CreateSession),
        b"xrDestroySession" => erase(mock_destroy_session as xr::pfn::DestroySession),
        b"xrBeginSession" => erase(mock_begin_session as xr::pfn::BeginSession),
        b"xrEndSession" => erase(mock_destroy_session as xr::pfn::EndSession),
        b"xrCreateReferenceSpace" => erase(mock_create_space as xr::pfn::CreateReferenceSpace),
        b"xrDestroySpace" => erase(mock_destroy_space as xr::pfn::DestroySpace),
        b"xrLocateViews" => erase(mock_locate as xr::pfn::LocateViews),
        b"xrEndFrame" => erase(mock_end_frame as xr::pfn::EndFrame),
        b"xrPollEvent" => erase(mock_poll_event as xr::pfn::PollEvent),
        b"xrEnumerateInstanceExtensionProperties" => {
            erase(mock_enumerate as xr::pfn::EnumerateInstanceExtensionProperties)
        }
        b"xrConvertTimeToTimespecTimeKHR" => {
            erase(mock_convert as xr::pfn::ConvertTimeToTimespecTimeKHR)
        }
        _ => return xr::Result::ERROR_FUNCTION_UNSUPPORTED,
    };
    // SAFETY: caller supplies writable generic function-pointer output storage.
    unsafe {
        *output = Some(function);
    }
    xr::Result::SUCCESS
}

unsafe extern "system" fn mock_create_instance(
    info: *const xr::InstanceCreateInfo,
    layer: *const xr::ApiLayerCreateInfo,
    output: *mut xr::Instance,
) -> xr::Result {
    if info.is_null() || layer.is_null() || output.is_null() {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    // SAFETY: creation ABI caller guarantees valid initialized input and output.
    unsafe {
        FORWARDED_EXTENSION_COUNT.store((*info).enabled_extension_count, Ordering::Relaxed);
        if !(*layer).next_info.is_null() {
            return xr::Result::ERROR_INITIALIZATION_FAILED;
        }
        *output = xr::Instance::from_raw(10);
    }
    xr::Result::SUCCESS
}

unsafe extern "system" fn mock_destroy_instance(_instance: xr::Instance) -> xr::Result {
    xr::Result::SUCCESS
}
unsafe extern "system" fn mock_destroy_session(_session: xr::Session) -> xr::Result {
    xr::Result::SUCCESS
}
unsafe extern "system" fn mock_destroy_space(_space: xr::Space) -> xr::Result {
    xr::Result::SUCCESS
}
unsafe extern "system" fn mock_begin_session(
    _session: xr::Session,
    _info: *const xr::SessionBeginInfo,
) -> xr::Result {
    xr::Result::SUCCESS
}
unsafe extern "system" fn mock_end_frame(
    _session: xr::Session,
    info: *const xr::FrameEndInfo,
) -> xr::Result {
    if info.is_null() || info as u64 != EXPECTED_END_INFO.load(Ordering::Relaxed) {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    // SAFETY: host harness owns this initialized FrameEndInfo and its live layers.
    let input = unsafe { &*info };
    if input.layer_count != 0 {
        // SAFETY: this harness supplies exactly one valid stereo projection layer.
        let projection = unsafe { &*(*input.layers).cast::<xr::CompositionLayerProjection>() };
        // SAFETY: projection has exactly two view elements in the harness.
        let right = unsafe { &*projection.views.add(1) };
        if input.layer_count != 1
            || projection.view_count != 2
            || right.sub_image.image_array_index != 1
            || right.sub_image.image_rect.extent.width != 1280
        {
            return xr::Result::ERROR_VALIDATION_FAILURE;
        }
    }
    if END_FRAME_MODE.load(Ordering::Relaxed) != 0 {
        return xr::Result::SESSION_LOSS_PENDING;
    }
    xr::Result::SUCCESS
}

unsafe extern "system" fn mock_create_session(
    _instance: xr::Instance,
    _info: *const xr::SessionCreateInfo,
    output: *mut xr::Session,
) -> xr::Result {
    if output.is_null() {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    // SAFETY: caller supplied writable output for successful xrCreateSession.
    unsafe {
        *output = xr::Session::from_raw(20);
    }
    xr::Result::SUCCESS
}

unsafe extern "system" fn mock_create_space(
    _session: xr::Session,
    _info: *const xr::ReferenceSpaceCreateInfo,
    output: *mut xr::Space,
) -> xr::Result {
    if output.is_null() {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    // SAFETY: caller supplied writable output for successful xrCreateReferenceSpace.
    unsafe {
        *output = xr::Space::from_raw(NEXT_SPACE.fetch_add(1, Ordering::Relaxed));
    }
    xr::Result::SUCCESS
}

unsafe extern "system" fn mock_enumerate(
    _layer: *const c_char,
    capacity: u32,
    count: *mut u32,
    properties: *mut xr::ExtensionProperties,
) -> xr::Result {
    if count.is_null() || (capacity != 0 && properties.is_null()) {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    // SAFETY: the caller provides count and, when requested, one writable property.
    unsafe {
        *count = 1;
        if capacity > 0 {
            (*properties).extension_name = [0; xr::MAX_EXTENSION_NAME_SIZE];
            for (target, value) in (*properties)
                .extension_name
                .iter_mut()
                .zip(xr::KHR_CONVERT_TIMESPEC_TIME_EXTENSION_NAME)
            {
                *target = *value as c_char;
            }
            (*properties).extension_version = 1;
        }
    }
    xr::Result::SUCCESS
}

unsafe extern "system" fn mock_convert(
    instance: xr::Instance,
    time: xr::Time,
    output: *mut libc::timespec,
) -> xr::Result {
    CONVERSION_CALLS.fetch_add(1, Ordering::Relaxed);
    if output.is_null() || CONVERT_MODE.load(Ordering::Relaxed) == 1 {
        return xr::Result::ERROR_TIME_INVALID;
    }
    if CONVERT_MODE.load(Ordering::Relaxed) == 3 {
        let poll = *CONVERSION_POLL.lock().expect("mock poll lock");
        if let Some(poll) = poll {
            EVENT.store(3, Ordering::Relaxed);
            let mut buffer = xr::EventDataBuffer {
                ty: xr::EventDataBuffer::TYPE,
                next: ptr::null(),
                varying: [0; 4000],
            };
            // SAFETY: the stored callback belongs to the live negotiated layer;
            // this synchronous harness owns the initialized event buffer.
            if unsafe { poll(instance, &mut buffer) } != xr::Result::SUCCESS {
                return xr::Result::ERROR_RUNTIME_FAILURE;
            }
        }
    }
    let Some(ns) = time
        .as_nanos()
        .checked_sub(TIME_EPOCH_OFFSET)
        .filter(|value| *value >= 0)
    else {
        return xr::Result::ERROR_TIME_INVALID;
    };
    // SAFETY: the caller allocated writable timespec storage. Epoch offset
    // ensures the layer cannot pass the test by reinterpreting XrTime as PC ns.
    unsafe {
        *output = libc::timespec {
            tv_sec: ns / 1_000_000_000,
            tv_nsec: if CONVERT_MODE.load(Ordering::Relaxed) == 2 {
                1_000_000_000
            } else {
                ns % 1_000_000_000
            },
        };
    }
    xr::Result::SUCCESS
}

unsafe extern "system" fn mock_locate(
    _session: xr::Session,
    _info: *const xr::ViewLocateInfo,
    state: *mut xr::ViewState,
    capacity: u32,
    count: *mut u32,
    views: *mut xr::View,
) -> xr::Result {
    if LOCATE_MODE.load(Ordering::Relaxed) == 1 {
        return xr::Result::ERROR_TIME_INVALID;
    }
    if state.is_null() || count.is_null() || (capacity != 0 && views.is_null()) {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    let required = VIEW_COUNT.load(Ordering::Relaxed);
    // SAFETY: the caller supplies writable count/state and capacity view entries.
    unsafe {
        *count = required;
        (*state).view_state_flags = if FLAGS_VALID.load(Ordering::Relaxed) {
            valid_flags()
        } else {
            xr::ViewStateFlags::EMPTY
        };
        if capacity > 0 {
            if capacity < required {
                return xr::Result::ERROR_SIZE_INSUFFICIENT;
            }
            for index in 0..required as usize {
                (*views.add(index)).pose = runtime_eye(index);
                (*views.add(index)).fov = runtime_fov();
            }
        }
    }
    if LOCATE_MODE.load(Ordering::Relaxed) == 2 {
        xr::Result::SESSION_LOSS_PENDING
    } else {
        xr::Result::SUCCESS
    }
}

unsafe extern "system" fn mock_poll_event(
    _instance: xr::Instance,
    buffer: *mut xr::EventDataBuffer,
) -> xr::Result {
    if buffer.is_null() {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    match EVENT.swap(0, Ordering::Relaxed) {
        1 => {
            let event = xr::EventDataSessionStateChanged {
                ty: xr::EventDataSessionStateChanged::TYPE,
                next: ptr::null(),
                session: xr::Session::from_raw(20),
                state: xr::SessionState::FOCUSED,
                time: xr::Time::from_nanos(1),
            };
            // SAFETY: the Khronos event buffer is aligned and larger than this payload.
            unsafe {
                ptr::write(buffer.cast::<xr::EventDataSessionStateChanged>(), event);
            }
        }
        3 => {
            let event = xr::EventDataReferenceSpaceChangePending {
                ty: xr::EventDataReferenceSpaceChangePending::TYPE,
                next: ptr::null(),
                session: xr::Session::from_raw(20),
                reference_space_type: xr::ReferenceSpaceType::LOCAL,
                change_time: xr::Time::from_nanos(CHANGE_TIME.load(Ordering::Relaxed)),
                pose_valid: xr::TRUE,
                pose_in_previous_space: identity_pose([0.1, 0.0, 0.0]),
            };
            // SAFETY: the Khronos event buffer is aligned and larger than this payload.
            unsafe {
                ptr::write(
                    buffer.cast::<xr::EventDataReferenceSpaceChangePending>(),
                    event,
                );
            }
        }
        _ => return xr::Result::EVENT_UNAVAILABLE,
    }
    xr::Result::SUCCESS
}

struct PrivateDirectory(PathBuf);
impl PrivateDirectory {
    fn new() -> Result<Self, String> {
        let epoch = ServerEpoch::generate().map_err(|error| error.to_string())?;
        let suffix = u64::from_le_bytes(
            epoch.as_bytes()[..8]
                .try_into()
                .map_err(|_| "epoch length")?,
        );
        let path =
            std::env::temp_dir().join(format!("snailxr-pcvr-{}-{suffix:x}", std::process::id()));
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&path)
            .map_err(|error| error.to_string())?;
        Ok(Self(path))
    }
}
impl Drop for PrivateDirectory {
    fn drop(&mut self) {
        let _ = fs::remove_dir(&self.0);
    }
}

struct FixtureProcess(Child);
impl FixtureProcess {
    fn start(socket: &Path, duration_ms: u64) -> Result<Self, String> {
        let child = Command::new(std::env::current_exe().map_err(|error| error.to_string())?)
            .arg("pose-fixture")
            .arg(socket)
            .arg(duration_ms.to_string())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .map_err(|error| error.to_string())?;
        let mut source = Self(child);
        let started = Instant::now();
        while !socket.exists() {
            if let Some(status) = source.0.try_wait().map_err(|error| error.to_string())? {
                return Err(format!("fixture exited before readiness: {status}"));
            }
            if started.elapsed() > Duration::from_secs(1) {
                return Err("fixture socket readiness timed out".into());
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        Ok(source)
    }
    fn wait(&mut self) -> Result<(), String> {
        let started = Instant::now();
        loop {
            if let Some(status) = self.0.try_wait().map_err(|error| error.to_string())? {
                return require(status.success(), "fixture process failed");
            }
            if started.elapsed() > Duration::from_secs(5) {
                return Err("finite fixture did not exit".into());
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}
impl Drop for FixtureProcess {
    fn drop(&mut self) {
        if self.0.try_wait().ok().flatten().is_none() {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}
