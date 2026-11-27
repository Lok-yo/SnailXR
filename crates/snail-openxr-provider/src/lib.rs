#![doc = include_str!("../README.md")]

macro_rules! xr_try {
    ($value:expr) => {
        match $value {
            Ok(value) => value,
            Err(result) => return result,
        }
    };
}

mod calibration_worker;
mod frames;
mod graphics;
mod lifecycle;
mod sessions;
mod spaces;
mod tracking;

use frames::*;
use graphics::*;
use sessions::*;
use spaces::*;

use std::ffi::{c_char, CStr};
use std::mem::{size_of, transmute_copy};
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

use ash::{vk, vk::Handle as VkHandle};
use openxr_sys::{self as xr, Handle};
use snail_core::{FrameId, TimestampNs};
use snail_gpu::{CapturePool, CapturedEye, GpuDevice, GpuImage, SubmitResult};
use snail_local_ipc::SystemMonotonicClock;
use snail_runtime::CalibrationSlot;

pub use calibration_worker::{CalibrationWorker, CalibrationWorkerConfig, CalibrationWorkerReport};
pub use tracking::{
    app_space_binding, calibration_revocation_handle, calibration_status, install_calibration,
    last_view_tracking, revoke_calibration, submit_calibrated_tracking, CalibrationRevocation,
    ProviderTrackingError, RemoteInputClaim,
};

use lifecycle::ImageOrder;

const API_VERSION: xr::Version = xr::Version::new(1, 0, 34);
const SYSTEM: u64 = 1;
const PERIOD: i64 = 11_111_111;
const EXTENSIONS: [(&[u8], u32); 3] = [
    (xr::MND_HEADLESS_EXTENSION_NAME, 3),
    (xr::KHR_VULKAN_ENABLE_EXTENSION_NAME, 8),
    (xr::KHR_CONVERT_TIMESPEC_TIME_EXTENSION_NAME, 1),
];

#[derive(Clone, Copy, Debug, Default)]
pub struct ProviderReport {
    pub sessions_created: u64,
    pub frames_ended: u64,
    pub captured_eyes: u64,
    pub capture_drops: u64,
    pub last_frame_id: Option<FrameId>,
}

struct InstanceData {
    handle: u64,
    headless: bool,
    vulkan: bool,
    timespec: bool,
    graphics_requirements: bool,
    physical: Option<u64>,
}
#[derive(Clone, Copy)]
struct SpaceData {
    handle: u64,
    logical_id: u64,
    kind: xr::ReferenceSpaceType,
    offset: [f32; 3],
}
#[derive(Clone, Copy, Eq, PartialEq)]
enum FramePhase {
    Idle,
    Waiting,
    Waited,
    Begun,
}
struct SwapchainData {
    handle: u64,
    images: [Arc<GpuImage>; 3],
    order: ImageOrder,
}
struct SessionData {
    handle: u64,
    app_epoch: u128,
    next_space_id: u64,
    calibration: CalibrationSlot,
    calibration_revocation: Arc<AtomicU64>,
    calibration_worker_claim: Option<Arc<AtomicBool>>,
    applied_revocation: u64,
    remote_input: bool,
    // One historical successful LOCAL view query, not another tracking queue.
    last_view_tracking: Option<(u64, i64, snail_runtime::CalibratedTracking)>,
    lifecycle: xr::SessionState,
    running: bool,
    phase: FramePhase,
    last_prediction: i64,
    graphics: Option<GpuDevice>,
    spaces: [Option<SpaceData>; 8],
    swapchains: [Option<SwapchainData>; 2],
    capture: Option<Arc<Mutex<CapturePool>>>,
}
struct State {
    next_handle: u64,
    next_frame: FrameId,
    instance: Option<InstanceData>,
    session: Option<SessionData>,
    events: [Option<(u64, xr::SessionState, i64)>; 16],
    report: ProviderReport,
}
impl Default for State {
    fn default() -> Self {
        Self {
            next_handle: 1,
            next_frame: FrameId::new(1),
            instance: None,
            session: None,
            events: [None; 16],
            report: ProviderReport::default(),
        }
    }
}
impl State {
    fn handle(&mut self) -> Result<u64, xr::Result> {
        let value = self.next_handle;
        self.next_handle = value
            .checked_add(1)
            .ok_or(xr::Result::ERROR_LIMIT_REACHED)?;
        Ok(value)
    }
    fn instance(&self, handle: xr::Instance) -> Result<&InstanceData, xr::Result> {
        self.instance
            .as_ref()
            .filter(|value| value.handle == handle.into_raw())
            .ok_or(xr::Result::ERROR_HANDLE_INVALID)
    }
    fn session(&mut self, handle: xr::Session) -> Result<&mut SessionData, xr::Result> {
        self.session
            .as_mut()
            .filter(|value| value.handle == handle.into_raw())
            .ok_or(xr::Result::ERROR_HANDLE_INVALID)
    }
    fn push_events(&mut self, session: u64, states: &[xr::SessionState]) -> Result<(), xr::Result> {
        if self.events.iter().filter(|slot| slot.is_none()).count() < states.len() {
            return Err(xr::Result::ERROR_LIMIT_REACHED);
        }
        let time = i64::try_from(
            SystemMonotonicClock
                .now()
                .map_err(|_| xr::Result::ERROR_RUNTIME_FAILURE)?
                .as_nanos(),
        )
        .map_err(|_| xr::Result::ERROR_RUNTIME_FAILURE)?;
        for state in states {
            if let Some(slot) = self.events.iter_mut().find(|slot| slot.is_none()) {
                *slot = Some((session, *state, time));
            }
        }
        Ok(())
    }
}
static STATE: OnceLock<Mutex<State>> = OnceLock::new();
fn locked() -> Result<MutexGuard<'static, State>, xr::Result> {
    STATE
        .get_or_init(|| Mutex::new(State::default()))
        .try_lock()
        .map_err(|_| xr::Result::ERROR_RUNTIME_FAILURE)
}

/// Provider diagnostics; never a headset pose or frame channel.
pub fn report() -> Result<ProviderReport, xr::Result> {
    Ok(locked()?.report)
}

/// Current session's bounded GPU accounting; diagnostic only, not a resource IPC.
pub fn capture_report() -> Result<Option<snail_gpu::CaptureReport>, xr::Result> {
    let pool = locked()?
        .session
        .as_ref()
        .and_then(|session| session.capture.as_ref())
        .cloned();
    pool.map(|pool| {
        pool.try_lock()
            .map(|pool| pool.report())
            .map_err(|_| xr::Result::ERROR_RUNTIME_FAILURE)
    })
    .transpose()
}

/// One session's owned bounded readback pool. It has no callback/state lock,
/// no FIFO and no borrowed image handle exposed to the consumer.
pub struct CaptureConsumer(Arc<Mutex<CapturePool>>);
impl CaptureConsumer {
    pub fn try_take(&self) -> Result<Option<CapturedEye>, String> {
        let mut pool = match self.0.try_lock() {
            Ok(pool) => pool,
            Err(std::sync::TryLockError::WouldBlock) => return Ok(None),
            Err(_) => return Err("owned capture pool poisoned".into()),
        };
        pool.try_take().map_err(|error| error.to_string())
    }
}

/// Obtain before starting the sole capture consumer, outside frame callbacks.
/// # Safety
/// The app's borrowed Vulkan instance/device/queue must outlive this consumer,
/// including pending captures. Join/drop it before destroying the app graphics
/// context. This is not a portable or cross-process GPU handle.
pub unsafe fn capture_consumer() -> Result<CaptureConsumer, String> {
    let state = locked().map_err(|result| format!("provider: {result:?}"))?;
    Ok(CaptureConsumer(
        state
            .session
            .as_ref()
            .ok_or("no provider session")?
            .capture
            .as_ref()
            .ok_or("no graphics capture pool")?
            .clone(),
    ))
}

/// Laboratory consumer only: readback allocates and must not run in XR callbacks.
pub fn take_capture() -> Result<Option<CapturedEye>, String> {
    // SAFETY: this synchronous readback's guard never escapes; the owning app
    // already must serialize graphics/session teardown with provider calls.
    unsafe { capture_consumer()? }.try_take()
}

/// # Safety
/// Loader pointers must refer to initialized correctly sized ABI structures.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn xrNegotiateLoaderRuntimeInterface(
    loader: *const xr::NegotiateLoaderInfo,
    request: *mut xr::NegotiateRuntimeRequest,
) -> xr::Result {
    if loader.is_null() || request.is_null() {
        return xr::Result::ERROR_INITIALIZATION_FAILED;
    }
    // SAFETY: caller supplies loader-owned readable/writable negotiation storage.
    let (loader, request) = unsafe { (&*loader, &mut *request) };
    if loader.struct_type != xr::LoaderInterfaceStructs::LOADER_INFO
        || loader.struct_version != xr::LOADER_INFO_STRUCT_VERSION as u32
        || loader.struct_size != size_of::<xr::NegotiateLoaderInfo>()
        || request.struct_type != xr::LoaderInterfaceStructs::RUNTIME_REQUEST
        || request.struct_version != xr::RUNTIME_INFO_STRUCT_VERSION as u32
        || request.struct_size != size_of::<xr::NegotiateRuntimeRequest>()
        || loader.min_interface_version > 1
        || loader.max_interface_version < 1
        || loader.min_api_version > API_VERSION
        || loader.max_api_version < xr::Version::new(1, 0, 0)
    {
        return xr::Result::ERROR_INITIALIZATION_FAILED;
    }
    request.runtime_interface_version = 1;
    request.runtime_api_version = API_VERSION.min(loader.max_api_version);
    request.get_instance_proc_addr = Some(get_proc);
    xr::Result::SUCCESS
}

fn erase<T: Copy>(function: T) -> xr::pfn::VoidFunction {
    // SAFETY: all call sites pair a generated Khronos function pointer with its
    // command name; platform function-pointer representations have equal size.
    unsafe { transmute_copy(&function) }
}

unsafe extern "system" fn get_proc(
    instance: xr::Instance,
    name: *const c_char,
    output: *mut Option<xr::pfn::VoidFunction>,
) -> xr::Result {
    if name.is_null() || output.is_null() {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    // SAFETY: OpenXR valid usage supplies a NUL-terminated name and writable output.
    let name = unsafe {
        *output = None;
        CStr::from_ptr(name)
    }
    .to_bytes();
    if instance == xr::Instance::NULL {
        if !matches!(
            name,
            b"xrGetInstanceProcAddr"
                | b"xrCreateInstance"
                | b"xrEnumerateInstanceExtensionProperties"
        ) {
            return xr::Result::ERROR_HANDLE_INVALID;
        }
    } else {
        let state = xr_try!(locked());
        let data = xr_try!(state.instance(instance));
        if name.starts_with(b"xrGetVulkan") && !data.vulkan
            || matches!(
                name,
                b"xrConvertTimeToTimespecTimeKHR" | b"xrConvertTimespecTimeToTimeKHR"
            ) && !data.timespec
        {
            return xr::Result::ERROR_FUNCTION_UNSUPPORTED;
        }
    }
    macro_rules! command {
        ($function:ident, $type:ident) => {
            Some(erase($function as xr::pfn::$type))
        };
    }
    let function = match name {
        b"xrGetInstanceProcAddr" => command!(get_proc, GetInstanceProcAddr),
        b"xrCreateInstance" => command!(create_instance, CreateInstance),
        b"xrDestroyInstance" => command!(destroy_instance, DestroyInstance),
        b"xrEnumerateInstanceExtensionProperties" => {
            command!(enumerate_extensions, EnumerateInstanceExtensionProperties)
        }
        b"xrGetInstanceProperties" => command!(instance_properties, GetInstanceProperties),
        b"xrGetSystem" => command!(get_system, GetSystem),
        b"xrGetSystemProperties" => command!(system_properties, GetSystemProperties),
        b"xrEnumerateViewConfigurations" => {
            command!(view_configurations, EnumerateViewConfigurations)
        }
        b"xrGetViewConfigurationProperties" => {
            command!(view_properties, GetViewConfigurationProperties)
        }
        b"xrEnumerateViewConfigurationViews" => {
            command!(view_descriptions, EnumerateViewConfigurationViews)
        }
        b"xrEnumerateEnvironmentBlendModes" => {
            command!(blend_modes, EnumerateEnvironmentBlendModes)
        }
        b"xrCreateSession" => command!(create_session, CreateSession),
        b"xrDestroySession" => command!(destroy_session, DestroySession),
        b"xrBeginSession" => command!(begin_session, BeginSession),
        b"xrRequestExitSession" => command!(request_exit, RequestExitSession),
        b"xrEndSession" => command!(end_session, EndSession),
        b"xrPollEvent" => command!(poll_event, PollEvent),
        b"xrEnumerateReferenceSpaces" => command!(reference_spaces, EnumerateReferenceSpaces),
        b"xrCreateReferenceSpace" => command!(create_space, CreateReferenceSpace),
        b"xrDestroySpace" => command!(destroy_space, DestroySpace),
        b"xrLocateSpace" => command!(locate_space, LocateSpace),
        b"xrLocateViews" => command!(locate_views, LocateViews),
        b"xrWaitFrame" => command!(wait_frame, WaitFrame),
        b"xrBeginFrame" => command!(begin_frame, BeginFrame),
        b"xrEndFrame" => command!(end_frame, EndFrame),
        b"xrEnumerateSwapchainFormats" => command!(swapchain_formats, EnumerateSwapchainFormats),
        b"xrCreateSwapchain" => command!(create_swapchain, CreateSwapchain),
        b"xrDestroySwapchain" => command!(destroy_swapchain, DestroySwapchain),
        b"xrEnumerateSwapchainImages" => command!(swapchain_images, EnumerateSwapchainImages),
        b"xrAcquireSwapchainImage" => command!(acquire_image, AcquireSwapchainImage),
        b"xrWaitSwapchainImage" => command!(wait_image, WaitSwapchainImage),
        b"xrReleaseSwapchainImage" => command!(release_image, ReleaseSwapchainImage),
        b"xrGetVulkanGraphicsRequirementsKHR" => {
            command!(graphics_requirements, GetVulkanGraphicsRequirementsKHR)
        }
        b"xrGetVulkanGraphicsDeviceKHR" => command!(graphics_device, GetVulkanGraphicsDeviceKHR),
        b"xrGetVulkanInstanceExtensionsKHR" | b"xrGetVulkanDeviceExtensionsKHR" => {
            command!(graphics_extensions, GetVulkanInstanceExtensionsKHR)
        }
        b"xrConvertTimeToTimespecTimeKHR" => {
            command!(time_to_timespec, ConvertTimeToTimespecTimeKHR)
        }
        b"xrConvertTimespecTimeToTimeKHR" => {
            command!(timespec_to_time, ConvertTimespecTimeToTimeKHR)
        }
        _ => None,
    };
    // SAFETY: initialized writable function output belongs to this caller.
    unsafe {
        *output = function;
    }
    if function.is_some() {
        xr::Result::SUCCESS
    } else {
        xr::Result::ERROR_FUNCTION_UNSUPPORTED
    }
}

unsafe extern "system" fn enumerate_extensions(
    layer: *const c_char,
    capacity: u32,
    count: *mut u32,
    values: *mut xr::ExtensionProperties,
) -> xr::Result {
    if !layer.is_null() {
        return xr::Result::ERROR_API_LAYER_NOT_PRESENT;
    }
    if count.is_null() || capacity > 0 && values.is_null() {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    // SAFETY: caller provides count and capacity-described output array.
    unsafe {
        *count = EXTENSIONS.len() as u32;
    }
    if capacity == 0 {
        return xr::Result::SUCCESS;
    }
    if capacity < EXTENSIONS.len() as u32 {
        return xr::Result::ERROR_SIZE_INSUFFICIENT;
    }
    for (index, (name, version)) in EXTENSIONS.iter().enumerate() {
        // SAFETY: capacity was checked; valid usage initializes each output header.
        let value = unsafe { &mut *values.add(index) };
        if value.ty != xr::ExtensionProperties::TYPE {
            return xr::Result::ERROR_VALIDATION_FAILURE;
        }
        value.extension_name = [0; xr::MAX_EXTENSION_NAME_SIZE];
        for (target, byte) in value.extension_name.iter_mut().zip(*name) {
            *target = *byte as c_char;
        }
        value.extension_version = *version;
    }
    xr::Result::SUCCESS
}

unsafe extern "system" fn create_instance(
    info: *const xr::InstanceCreateInfo,
    output: *mut xr::Instance,
) -> xr::Result {
    if info.is_null() || output.is_null() {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    // SAFETY: caller owns initialized instance creation input during this call.
    let info = unsafe { &*info };
    if info.ty != xr::InstanceCreateInfo::TYPE
        || !info.next.is_null()
        || info.enabled_extension_count > 8
        || info.enabled_extension_count > 0 && info.enabled_extension_names.is_null()
    {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    if !info.create_flags.is_empty() || info.enabled_api_layer_count != 0 {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    if info.application_info.api_version < xr::Version::new(1, 0, 0) {
        return xr::Result::ERROR_API_VERSION_UNSUPPORTED;
    }
    if info.application_info.api_version > API_VERSION {
        return xr::Result::ERROR_API_VERSION_UNSUPPORTED;
    }
    let mut state = xr_try!(locked());
    if state.instance.is_some() {
        return xr::Result::ERROR_LIMIT_REACHED;
    }
    let mut data = InstanceData {
        handle: 0,
        headless: false,
        vulkan: false,
        timespec: false,
        graphics_requirements: false,
        physical: None,
    };
    for index in 0..info.enabled_extension_count as usize {
        // SAFETY: extension count names readable pointers to NUL-terminated names.
        let name = unsafe { *info.enabled_extension_names.add(index) };
        if name.is_null() {
            return xr::Result::ERROR_VALIDATION_FAILURE;
        }
        // SAFETY: nonnull extension name follows the OpenXR string ABI contract.
        match unsafe { CStr::from_ptr(name) }.to_bytes_with_nul() {
            xr::MND_HEADLESS_EXTENSION_NAME => data.headless = true,
            xr::KHR_VULKAN_ENABLE_EXTENSION_NAME => data.vulkan = true,
            xr::KHR_CONVERT_TIMESPEC_TIME_EXTENSION_NAME => data.timespec = true,
            _ => return xr::Result::ERROR_EXTENSION_NOT_PRESENT,
        }
    }
    data.handle = xr_try!(state.handle());
    // SAFETY: writable handle output; values are monotonically allocated, not pointers.
    unsafe {
        *output = xr::Instance::from_raw(data.handle);
    }
    state.instance = Some(data);
    state.report = ProviderReport::default();
    xr::Result::SUCCESS
}

unsafe extern "system" fn destroy_instance(instance: xr::Instance) -> xr::Result {
    let mut state = xr_try!(locked());
    xr_try!(state.instance(instance));
    // Session Drop destroys capture before its swapchain/app resources, off frame path.
    state.session = None;
    state.instance = None;
    state.events = [None; 16];
    xr::Result::SUCCESS
}

unsafe extern "system" fn instance_properties(
    instance: xr::Instance,
    output: *mut xr::InstanceProperties,
) -> xr::Result {
    let state = xr_try!(locked());
    xr_try!(state.instance(instance));
    if output.is_null() {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    // SAFETY: valid usage supplies writable initialized output header.
    let output = unsafe { &mut *output };
    if output.ty != xr::InstanceProperties::TYPE {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    output.runtime_version = xr::Version::new(0, 1, 0);
    output.runtime_name = [0; xr::MAX_RUNTIME_NAME_SIZE];
    for (target, byte) in output
        .runtime_name
        .iter_mut()
        .zip(b"SnailXR experimental synthetic provider\0")
    {
        *target = *byte as c_char;
    }
    xr::Result::SUCCESS
}

unsafe extern "system" fn get_system(
    instance: xr::Instance,
    info: *const xr::SystemGetInfo,
    output: *mut xr::SystemId,
) -> xr::Result {
    let state = xr_try!(locked());
    xr_try!(state.instance(instance));
    if info.is_null() || output.is_null() {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    // SAFETY: readable system request and writable ID output follow valid usage.
    let info = unsafe { &*info };
    if info.ty != xr::SystemGetInfo::TYPE || !info.next.is_null() {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    if info.form_factor != xr::FormFactor::HEAD_MOUNTED_DISPLAY {
        return xr::Result::ERROR_FORM_FACTOR_UNSUPPORTED;
    }
    // SAFETY: checked writable output; this provider owns its one synthetic system.
    unsafe {
        *output = xr::SystemId::from_raw(SYSTEM);
    }
    xr::Result::SUCCESS
}

fn system(state: &State, instance: xr::Instance, id: xr::SystemId) -> Result<(), xr::Result> {
    state.instance(instance)?;
    if id.into_raw() != SYSTEM {
        Err(xr::Result::ERROR_SYSTEM_INVALID)
    } else {
        Ok(())
    }
}

unsafe extern "system" fn system_properties(
    instance: xr::Instance,
    id: xr::SystemId,
    output: *mut xr::SystemProperties,
) -> xr::Result {
    let state = xr_try!(locked());
    xr_try!(system(&state, instance, id));
    if output.is_null() {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    // SAFETY: caller supplies writable initialized system property storage.
    let output = unsafe { &mut *output };
    if output.ty != xr::SystemProperties::TYPE || !output.next.is_null() {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    output.system_id = id;
    output.vendor_id = 0;
    output.system_name = [0; xr::MAX_SYSTEM_NAME_SIZE];
    for (target, byte) in output
        .system_name
        .iter_mut()
        .zip(b"SnailXR synthetic HMD (not Quest tracking)\0")
    {
        *target = *byte as c_char;
    }
    output.graphics_properties = xr::SystemGraphicsProperties {
        max_swapchain_image_width: 2048,
        max_swapchain_image_height: 2048,
        max_layer_count: 1,
    };
    output.tracking_properties = xr::SystemTrackingProperties {
        orientation_tracking: xr::TRUE,
        position_tracking: xr::TRUE,
    };
    xr::Result::SUCCESS
}

unsafe fn enumerate<T: Copy>(
    items: &[T],
    capacity: u32,
    count: *mut u32,
    values: *mut T,
) -> xr::Result {
    if count.is_null() || capacity > 0 && values.is_null() {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    // SAFETY: caller owns count; capacity specifies storage readable/writable for T.
    unsafe {
        *count = items.len() as u32;
    }
    if capacity == 0 {
        return xr::Result::SUCCESS;
    }
    if capacity < items.len() as u32 {
        return xr::Result::ERROR_SIZE_INSUFFICIENT;
    }
    // SAFETY: checked capacity contains items.len() output entries, disjoint from input.
    unsafe {
        ptr::copy_nonoverlapping(items.as_ptr(), values, items.len());
    }
    xr::Result::SUCCESS
}

unsafe extern "system" fn view_configurations(
    instance: xr::Instance,
    id: xr::SystemId,
    capacity: u32,
    count: *mut u32,
    values: *mut xr::ViewConfigurationType,
) -> xr::Result {
    let state = xr_try!(locked());
    xr_try!(system(&state, instance, id));
    // SAFETY: forwarded valid usage output array for the fixed supported stereo enum.
    unsafe {
        enumerate(
            &[xr::ViewConfigurationType::PRIMARY_STEREO],
            capacity,
            count,
            values,
        )
    }
}

unsafe extern "system" fn view_properties(
    instance: xr::Instance,
    id: xr::SystemId,
    kind: xr::ViewConfigurationType,
    output: *mut xr::ViewConfigurationProperties,
) -> xr::Result {
    let state = xr_try!(locked());
    xr_try!(system(&state, instance, id));
    if kind != xr::ViewConfigurationType::PRIMARY_STEREO {
        return xr::Result::ERROR_VIEW_CONFIGURATION_TYPE_UNSUPPORTED;
    }
    if output.is_null() {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    // SAFETY: checked property pointer refers to caller's initialized header/storage.
    let output = unsafe { &mut *output };
    if output.ty != xr::ViewConfigurationProperties::TYPE {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    output.view_configuration_type = kind;
    output.fov_mutable = xr::FALSE;
    xr::Result::SUCCESS
}

unsafe extern "system" fn view_descriptions(
    instance: xr::Instance,
    id: xr::SystemId,
    kind: xr::ViewConfigurationType,
    capacity: u32,
    count: *mut u32,
    views: *mut xr::ViewConfigurationView,
) -> xr::Result {
    let state = xr_try!(locked());
    xr_try!(system(&state, instance, id));
    if kind != xr::ViewConfigurationType::PRIMARY_STEREO {
        return xr::Result::ERROR_VIEW_CONFIGURATION_TYPE_UNSUPPORTED;
    }
    if count.is_null() || capacity > 0 && views.is_null() {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    // SAFETY: count is writable and an adequate view array has initialized headers.
    unsafe {
        *count = 2;
    }
    if capacity == 0 {
        return xr::Result::SUCCESS;
    }
    if capacity < 2 {
        return xr::Result::ERROR_SIZE_INSUFFICIENT;
    }
    for index in 0..2 {
        // SAFETY: capacity includes both view structures throughout this call.
        let view = unsafe { &mut *views.add(index) };
        if view.ty != xr::ViewConfigurationView::TYPE || !view.next.is_null() {
            return xr::Result::ERROR_VALIDATION_FAILURE;
        }
        view.recommended_image_rect_width = 64;
        view.recommended_image_rect_height = 64;
        view.max_image_rect_width = 2048;
        view.max_image_rect_height = 2048;
        view.recommended_swapchain_sample_count = 1;
        view.max_swapchain_sample_count = 1;
    }
    xr::Result::SUCCESS
}

unsafe extern "system" fn blend_modes(
    instance: xr::Instance,
    id: xr::SystemId,
    kind: xr::ViewConfigurationType,
    capacity: u32,
    count: *mut u32,
    modes: *mut xr::EnvironmentBlendMode,
) -> xr::Result {
    let state = xr_try!(locked());
    xr_try!(system(&state, instance, id));
    if kind != xr::ViewConfigurationType::PRIMARY_STEREO {
        return xr::Result::ERROR_VIEW_CONFIGURATION_TYPE_UNSUPPORTED;
    }
    // SAFETY: valid capacity/count/modes output ABI; opaque is the only supported mode.
    unsafe { enumerate(&[xr::EnvironmentBlendMode::OPAQUE], capacity, count, modes) }
}

impl Drop for SessionData {
    fn drop(&mut self) {
        if let Some(graphics) = &self.graphics {
            let _ = graphics.quiesce_lifecycle();
        }
        self.capture = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn event_admission_is_bounded_transactional_and_timestamps_the_transition() {
        let mut state = State::default();
        state
            .push_events(1, &[xr::SessionState::READY; 15])
            .unwrap();
        let before = state.events;
        assert_eq!(
            state.push_events(1, &[xr::SessionState::VISIBLE, xr::SessionState::FOCUSED]),
            Err(xr::Result::ERROR_LIMIT_REACHED)
        );
        assert_eq!(state.events, before);
        assert!(state.events[0].is_some_and(|(_, _, time)| time > 0));
    }

    #[test]
    fn exhausted_native_ids_do_not_wrap_or_alias_a_stale_handle() {
        let mut state = State {
            next_handle: u64::MAX,
            ..State::default()
        };
        assert_eq!(state.handle(), Err(xr::Result::ERROR_LIMIT_REACHED));
        assert_eq!(state.next_handle, u64::MAX);
    }
}
