//! Explicit OpenXR API layer used as the PC application interception boundary.
//!
//! This layer forwards application calls to the next OpenXR layer/runtime,
//! records bounded counters and LOCAL-space metadata, and can replace stereo
//! head poses using the explicitly enabled synthetic host prototype.

use std::ffi::{c_char, CStr};
use std::io::Write;
use std::mem::{size_of, transmute_copy};
use std::ptr;
use std::sync::atomic::{AtomicPtr, AtomicU64, Ordering};
use std::time::Instant;

use openxr_sys as xr;

mod clock_conversion;
mod config;
mod diagnostics;
mod injection;
mod pose_math;
mod pose_worker;
mod projection;
mod space_registry;
#[cfg(test)]
mod test_support;

use clock_conversion::TimeConverter;
use config::WorkerConfig;
use diagnostics::TimingHistogram;
use injection::{Fallback, PosePolicy};
use pose_worker::{PoseWorker, ReadError};
use projection::ProjectionObserver;
use space_registry::{Lookup, SpaceRegistry};

const LAYER_NAME: &[u8] = b"XR_APILAYER_SNAILXR_stream\0";
const XR_GET_INSTANCE_PROC_ADDR: &[u8] = b"xrGetInstanceProcAddr\0";
const XR_DESTROY_INSTANCE: &[u8] = b"xrDestroyInstance\0";
const XR_CREATE_SESSION: &[u8] = b"xrCreateSession\0";
const XR_DESTROY_SESSION: &[u8] = b"xrDestroySession\0";
const XR_BEGIN_SESSION: &[u8] = b"xrBeginSession\0";
const XR_END_SESSION: &[u8] = b"xrEndSession\0";
const XR_CREATE_REFERENCE_SPACE: &[u8] = b"xrCreateReferenceSpace\0";
const XR_DESTROY_SPACE: &[u8] = b"xrDestroySpace\0";
const XR_LOCATE_VIEWS: &[u8] = b"xrLocateViews\0";
const XR_END_FRAME: &[u8] = b"xrEndFrame\0";
const XR_POLL_EVENT: &[u8] = b"xrPollEvent\0";

static ACTIVE_DISPATCH: AtomicPtr<InstanceDispatch> = AtomicPtr::new(ptr::null_mut());

struct Counters {
    sessions_created: AtomicU64,
    sessions_destroyed: AtomicU64,
    locate_views_calls: AtomicU64,
    located_views: AtomicU64,
    end_frame_calls: AtomicU64,
    submitted_layers: AtomicU64,
    spaces_registered: AtomicU64,
    space_metadata_rejects: AtomicU64,
    reference_space_change_events: AtomicU64,
    locate_space_known: AtomicU64,
    locate_space_rejects: AtomicU64,
    locate_space_busy: AtomicU64,
    injected: AtomicU64,
    fallbacks: [AtomicU64; Fallback::COUNT],
    callback_timing: TimingHistogram,
    added_work_timing: TimingHistogram,
    conversion_timing: TimingHistogram,
    pose_age_timing: TimingHistogram,
}

impl Counters {
    fn new() -> Self {
        Self {
            sessions_created: AtomicU64::new(0),
            sessions_destroyed: AtomicU64::new(0),
            locate_views_calls: AtomicU64::new(0),
            located_views: AtomicU64::new(0),
            end_frame_calls: AtomicU64::new(0),
            submitted_layers: AtomicU64::new(0),
            spaces_registered: AtomicU64::new(0),
            space_metadata_rejects: AtomicU64::new(0),
            reference_space_change_events: AtomicU64::new(0),
            locate_space_known: AtomicU64::new(0),
            locate_space_rejects: AtomicU64::new(0),
            locate_space_busy: AtomicU64::new(0),
            injected: AtomicU64::new(0),
            fallbacks: std::array::from_fn(|_| AtomicU64::new(0)),
            callback_timing: TimingHistogram::default(),
            added_work_timing: TimingHistogram::default(),
            conversion_timing: TimingHistogram::default(),
            pose_age_timing: TimingHistogram::default(),
        }
    }
}

struct InstanceDispatch {
    next_get_instance_proc_addr: xr::pfn::GetInstanceProcAddr,
    next_destroy_instance: xr::pfn::DestroyInstance,
    next_create_session: xr::pfn::CreateSession,
    next_destroy_session: xr::pfn::DestroySession,
    next_begin_session: xr::pfn::BeginSession,
    next_end_session: xr::pfn::EndSession,
    next_create_reference_space: xr::pfn::CreateReferenceSpace,
    next_destroy_space: xr::pfn::DestroySpace,
    next_locate_views: xr::pfn::LocateViews,
    next_end_frame: xr::pfn::EndFrame,
    next_poll_event: xr::pfn::PollEvent,
    spaces: SpaceRegistry,
    time_converter: Option<TimeConverter>,
    pose_policy: Option<PosePolicy>,
    pose_worker: Option<PoseWorker>,
    projection: ProjectionObserver,
    counters: Counters,
}

/// Negotiates this explicit layer with the Khronos OpenXR loader.
///
/// # Safety
///
/// Non-null pointers must reference loader-owned, correctly sized structures;
/// a non-null `layer_name` must be NUL-terminated. This is the OpenXR loader
/// negotiation ABI contract.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn xrNegotiateLoaderApiLayerInterface(
    loader_info: *const xr::NegotiateLoaderInfo,
    layer_name: *const c_char,
    api_layer_request: *mut xr::NegotiateApiLayerRequest,
) -> xr::Result {
    if loader_info.is_null() || api_layer_request.is_null() {
        return xr::Result::ERROR_INITIALIZATION_FAILED;
    }

    // SAFETY: pointers are checked above; the loader supplies valid structures
    // and a NUL-terminated layer name according to the negotiation ABI.
    let loader_info = unsafe { &*loader_info };
    // The loader may pass a null layer name when a library implements only one
    // layer. Otherwise it supplies a valid NUL-terminated name.
    let requested_name_matches = if layer_name.is_null() {
        true
    } else {
        // SAFETY: a non-null layer name is loader-owned and NUL-terminated.
        unsafe { CStr::from_ptr(layer_name) }.to_bytes_with_nul() == LAYER_NAME
    };
    // SAFETY: `api_layer_request` was checked and is writable by contract.
    let request = unsafe { &mut *api_layer_request };
    if loader_info.struct_type != xr::LoaderInterfaceStructs::LOADER_INFO
        || loader_info.struct_version != xr::LOADER_INFO_STRUCT_VERSION as u32
        || loader_info.struct_size != size_of::<xr::NegotiateLoaderInfo>()
        || request.struct_type != xr::LoaderInterfaceStructs::API_LAYER_REQUEST
        || request.struct_version != xr::API_LAYER_INFO_STRUCT_VERSION as u32
        || request.struct_size != size_of::<xr::NegotiateApiLayerRequest>()
        || !requested_name_matches
    {
        return xr::Result::ERROR_INITIALIZATION_FAILED;
    }

    let interface_version = xr::CURRENT_LOADER_API_LAYER_VERSION as u32;
    if interface_version < loader_info.min_interface_version
        || interface_version > loader_info.max_interface_version
    {
        return xr::Result::ERROR_INITIALIZATION_FAILED;
    }
    let api_version = xr::CURRENT_API_VERSION.min(loader_info.max_api_version);
    if api_version < loader_info.min_api_version {
        return xr::Result::ERROR_INITIALIZATION_FAILED;
    }

    request.layer_interface_version = interface_version;
    request.layer_api_version = api_version;
    request.get_instance_proc_addr = Some(xr_get_instance_proc_addr);
    request.create_api_layer_instance = Some(xr_create_api_layer_instance);
    xr::Result::SUCCESS
}

unsafe extern "system" fn xr_create_api_layer_instance(
    create_info: *const xr::InstanceCreateInfo,
    api_layer_info: *const xr::ApiLayerCreateInfo,
    instance: *mut xr::Instance,
) -> xr::Result {
    if create_info.is_null() || api_layer_info.is_null() || instance.is_null() {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }

    // SAFETY: pointers are validated and the loader owns both structures for
    // the duration of this call as required by the API-layer creation ABI.
    let mut forwarded_info = unsafe { *api_layer_info };
    if forwarded_info.struct_type != xr::LoaderInterfaceStructs::API_LAYER_CREATE_INFO
        || forwarded_info.struct_version != xr::API_LAYER_CREATE_INFO_STRUCT_VERSION as u32
        || forwarded_info.struct_size != size_of::<xr::ApiLayerCreateInfo>()
        || forwarded_info.next_info.is_null()
    {
        return xr::Result::ERROR_INITIALIZATION_FAILED;
    }

    // SAFETY: `next_info` is validated above and remains valid through the
    // synchronous downstream create call.
    let next_info = unsafe { &*forwarded_info.next_info };
    if next_info.struct_type != xr::LoaderInterfaceStructs::API_LAYER_NEXT_INFO
        || next_info.struct_version != xr::API_LAYER_NEXT_INFO_STRUCT_VERSION as u32
        || next_info.struct_size != size_of::<xr::ApiLayerNextInfo>()
    {
        return xr::Result::ERROR_INITIALIZATION_FAILED;
    }
    let Some(next_gipa) = next_info.next_get_instance_proc_addr else {
        return xr::Result::ERROR_INITIALIZATION_FAILED;
    };
    let Some(next_create) = next_info.next_create_api_layer_instance else {
        return xr::Result::ERROR_INITIALIZATION_FAILED;
    };

    // Each layer must pass a private copy whose `next_info` advances one link.
    forwarded_info.next_info = next_info.next;
    // SAFETY: downstream receives the loader-owned create-info and our local
    // advanced copy for the duration of the call, as specified by the loader.
    let result = unsafe { next_create(create_info, &forwarded_info, instance) };
    if result != xr::Result::SUCCESS {
        return result;
    }

    // SAFETY: successful `xrCreateApiLayerInstance` writes a valid instance.
    let created_instance = unsafe { *instance };
    // The OpenXR loader supports one active XrInstance per process. Store the
    // immutable dispatch block atomically so frame callbacks never take locks.
    // SAFETY: create_info is loader-owned and valid for this successful creation.
    let Some(dispatch) = (unsafe { build_dispatch(next_gipa, created_instance, &*create_info) })
    else {
        // SAFETY: this instance was just created by the next layer/runtime.
        let _ = unsafe { next_gipa_destroy_instance(next_gipa, created_instance) };
        return xr::Result::ERROR_INITIALIZATION_FAILED;
    };
    let dispatch_ptr = Box::into_raw(Box::new(dispatch));
    if ACTIVE_DISPATCH
        .compare_exchange(
            ptr::null_mut(),
            dispatch_ptr,
            Ordering::AcqRel,
            Ordering::Acquire,
        )
        .is_err()
    {
        // SAFETY: `dispatch_ptr` was created above and was not published.
        unsafe { drop(Box::from_raw(dispatch_ptr)) };
        // SAFETY: this instance was just created by the next layer/runtime.
        let _ = unsafe { next_gipa_destroy_instance(next_gipa, created_instance) };
        return xr::Result::ERROR_INITIALIZATION_FAILED;
    }
    xr::Result::SUCCESS
}

unsafe fn next_gipa_destroy_instance(
    next_gipa: xr::pfn::GetInstanceProcAddr,
    instance: xr::Instance,
) -> xr::Result {
    // SAFETY: the function pointer comes from the loader's next-layer chain.
    let Some(destroy) = (unsafe {
        query_proc::<xr::pfn::DestroyInstance>(next_gipa, instance, XR_DESTROY_INSTANCE)
    }) else {
        return xr::Result::ERROR_INITIALIZATION_FAILED;
    };
    // SAFETY: forwards the just-created instance to its owning next layer.
    unsafe { destroy(instance) }
}

unsafe fn build_dispatch(
    next_gipa: xr::pfn::GetInstanceProcAddr,
    instance: xr::Instance,
    create_info: &xr::InstanceCreateInfo,
) -> Option<InstanceDispatch> {
    // SAFETY: caller supplies valid app creation data and the live downstream instance.
    let time_converter = unsafe { TimeConverter::discover(next_gipa, instance, create_info) };
    let (pose_policy, pose_worker) = match WorkerConfig::from_env() {
        Ok(Some(config)) if time_converter.is_some() => {
            let policy = config.policy;
            match PoseWorker::start(config) {
                Ok(worker) => (Some(policy), Some(worker)),
                Err(error) => {
                    eprintln!("SnailXR pose worker unavailable: {error}");
                    (None, None)
                }
            }
        }
        Ok(Some(_)) => {
            eprintln!("SnailXR synthetic pose profile requires the app-enabled XR_KHR_convert_timespec_time extension");
            (None, None)
        }
        Ok(None) => (None, None),
        Err(error) => {
            eprintln!("SnailXR pose configuration disabled: {error}");
            (None, None)
        }
    };
    // SAFETY: loader-provided function pointer and live instance are valid for
    // `xrGetInstanceProcAddr` calls made during layer initialization.
    Some(InstanceDispatch {
        next_get_instance_proc_addr: next_gipa,
        next_destroy_instance: unsafe { query_proc(next_gipa, instance, XR_DESTROY_INSTANCE)? },
        next_create_session: unsafe { query_proc(next_gipa, instance, XR_CREATE_SESSION)? },
        next_destroy_session: unsafe { query_proc(next_gipa, instance, XR_DESTROY_SESSION)? },
        next_begin_session: unsafe { query_proc(next_gipa, instance, XR_BEGIN_SESSION)? },
        next_end_session: unsafe { query_proc(next_gipa, instance, XR_END_SESSION)? },
        next_create_reference_space: unsafe {
            query_proc(next_gipa, instance, XR_CREATE_REFERENCE_SPACE)?
        },
        next_destroy_space: unsafe { query_proc(next_gipa, instance, XR_DESTROY_SPACE)? },
        next_locate_views: unsafe { query_proc(next_gipa, instance, XR_LOCATE_VIEWS)? },
        next_end_frame: unsafe { query_proc(next_gipa, instance, XR_END_FRAME)? },
        next_poll_event: unsafe { query_proc(next_gipa, instance, XR_POLL_EVENT)? },
        spaces: SpaceRegistry::default(),
        time_converter,
        pose_policy,
        pose_worker,
        projection: ProjectionObserver::default(),
        counters: Counters::new(),
    })
}

unsafe fn query_proc<T: Copy>(
    get_instance_proc_addr: xr::pfn::GetInstanceProcAddr,
    instance: xr::Instance,
    name: &'static [u8],
) -> Option<T> {
    let name = CStr::from_bytes_with_nul(name).ok()?;
    let mut function = None;
    // SAFETY: the name is NUL-terminated and the output pointer is writable.
    let result = unsafe { get_instance_proc_addr(instance, name.as_ptr(), &mut function) };
    if result != xr::Result::SUCCESS {
        return None;
    }
    let function = function?;
    if size_of::<T>() != size_of::<xr::pfn::VoidFunction>() {
        return None;
    }
    // SAFETY: OpenXR specifies that the returned generic function pointer has
    // the exact ABI/signature for the queried name. The caller pairs each name
    // with its generated `openxr-sys` function-pointer type; equal size is
    // checked above before copying the function-pointer representation.
    Some(unsafe { transmute_copy(&function) })
}

unsafe extern "system" fn xr_get_instance_proc_addr(
    instance: xr::Instance,
    name: *const c_char,
    function: *mut Option<xr::pfn::VoidFunction>,
) -> xr::Result {
    if name.is_null() || function.is_null() {
        return xr::Result::ERROR_VALIDATION_FAILURE;
    }
    // SAFETY: OpenXR requires `name` to be a valid NUL-terminated command name.
    let name = unsafe { CStr::from_ptr(name) }.to_bytes_with_nul();
    let intercept = match name {
        XR_GET_INSTANCE_PROC_ADDR => Some(erase_proc(
            xr_get_instance_proc_addr as xr::pfn::GetInstanceProcAddr,
        )),
        XR_DESTROY_INSTANCE => Some(erase_proc(xr_destroy_instance as xr::pfn::DestroyInstance)),
        XR_CREATE_SESSION => Some(erase_proc(xr_create_session as xr::pfn::CreateSession)),
        XR_DESTROY_SESSION => Some(erase_proc(xr_destroy_session as xr::pfn::DestroySession)),
        XR_BEGIN_SESSION => Some(erase_proc(xr_begin_session as xr::pfn::BeginSession)),
        XR_END_SESSION => Some(erase_proc(xr_end_session as xr::pfn::EndSession)),
        XR_CREATE_REFERENCE_SPACE => Some(erase_proc(
            xr_create_reference_space as xr::pfn::CreateReferenceSpace,
        )),
        XR_DESTROY_SPACE => Some(erase_proc(xr_destroy_space as xr::pfn::DestroySpace)),
        XR_LOCATE_VIEWS => Some(erase_proc(xr_locate_views as xr::pfn::LocateViews)),
        XR_END_FRAME => Some(erase_proc(xr_end_frame as xr::pfn::EndFrame)),
        XR_POLL_EVENT => Some(erase_proc(xr_poll_event as xr::pfn::PollEvent)),
        _ => None,
    };
    if let Some(intercept) = intercept {
        // SAFETY: `function` was validated and points to the requested output.
        unsafe { *function = Some(intercept) };
        return xr::Result::SUCCESS;
    }

    let dispatch = ACTIVE_DISPATCH.load(Ordering::Acquire);
    if dispatch.is_null() {
        return xr::Result::ERROR_HANDLE_INVALID;
    }
    // SAFETY: dispatch remains alive until xrDestroyInstance has returned;
    // OpenXR forbids using an instance after destruction.
    let dispatch = unsafe { &*dispatch };
    // SAFETY: this forwards the unchanged query down the instance chain.
    unsafe { (dispatch.next_get_instance_proc_addr)(instance, name.as_ptr().cast(), function) }
}

unsafe extern "system" fn xr_create_session(
    instance: xr::Instance,
    create_info: *const xr::SessionCreateInfo,
    session: *mut xr::Session,
) -> xr::Result {
    let dispatch = ACTIVE_DISPATCH.load(Ordering::Acquire);
    if dispatch.is_null() {
        return xr::Result::ERROR_HANDLE_INVALID;
    }
    // SAFETY: dispatch is the active immutable function table.
    let dispatch = unsafe { &*dispatch };
    // SAFETY: command arguments are passed through unchanged to the runtime.
    let result = unsafe { (dispatch.next_create_session)(instance, create_info, session) };
    if result == xr::Result::SUCCESS {
        if !session.is_null() {
            // SAFETY: successful xrCreateSession initializes this output handle.
            let _ = dispatch.spaces.record_session(unsafe { *session });
        }
        dispatch
            .counters
            .sessions_created
            .fetch_add(1, Ordering::Relaxed);
    }
    result
}

unsafe extern "system" fn xr_destroy_session(session: xr::Session) -> xr::Result {
    let dispatch = ACTIVE_DISPATCH.load(Ordering::Acquire);
    if dispatch.is_null() {
        return xr::Result::ERROR_HANDLE_INVALID;
    }
    // SAFETY: dispatch is the active immutable function table.
    let dispatch = unsafe { &*dispatch };
    // SAFETY: command argument is forwarded unchanged to the runtime.
    let result = unsafe { (dispatch.next_destroy_session)(session) };
    if result == xr::Result::SUCCESS {
        dispatch.spaces.remove_session(session);
        dispatch
            .counters
            .sessions_destroyed
            .fetch_add(1, Ordering::Relaxed);
    }
    result
}

unsafe extern "system" fn xr_begin_session(
    session: xr::Session,
    info: *const xr::SessionBeginInfo,
) -> xr::Result {
    let dispatch = ACTIVE_DISPATCH.load(Ordering::Acquire);
    if dispatch.is_null() {
        return xr::Result::ERROR_HANDLE_INVALID;
    }
    // SAFETY: active dispatch lives until app-synchronized instance destruction.
    let dispatch = unsafe { &*dispatch };
    // SAFETY: unchanged application arguments are forwarded down the live chain.
    let result = unsafe { (dispatch.next_begin_session)(session, info) };
    if result == xr::Result::SUCCESS {
        dispatch.spaces.set_running(session, true);
    }
    result
}

unsafe extern "system" fn xr_end_session(session: xr::Session) -> xr::Result {
    let dispatch = ACTIVE_DISPATCH.load(Ordering::Acquire);
    if dispatch.is_null() {
        return xr::Result::ERROR_HANDLE_INVALID;
    }
    // SAFETY: active dispatch lives until app-synchronized instance destruction.
    let dispatch = unsafe { &*dispatch };
    // SAFETY: session is forwarded unchanged to its owning downstream runtime.
    let result = unsafe { (dispatch.next_end_session)(session) };
    if result == xr::Result::SUCCESS {
        dispatch.spaces.set_running(session, false);
    }
    result
}

unsafe extern "system" fn xr_create_reference_space(
    session: xr::Session,
    create_info: *const xr::ReferenceSpaceCreateInfo,
    space: *mut xr::Space,
) -> xr::Result {
    let dispatch = ACTIVE_DISPATCH.load(Ordering::Acquire);
    if dispatch.is_null() {
        return xr::Result::ERROR_HANDLE_INVALID;
    }
    // SAFETY: dispatch is the active immutable function table.
    let dispatch = unsafe { &*dispatch };
    // SAFETY: arguments are forwarded unchanged to the runtime.
    let result = unsafe { (dispatch.next_create_reference_space)(session, create_info, space) };
    if result == xr::Result::SUCCESS && !create_info.is_null() && !space.is_null() {
        // SAFETY: success writes the created handle; the input structure is
        // valid for the duration of the API call under OpenXR valid usage.
        let (created_space, create_info) = unsafe { (*space, *create_info) };
        if create_info.reference_space_type == xr::ReferenceSpaceType::LOCAL {
            if dispatch
                .spaces
                .record_local(
                    session,
                    created_space,
                    create_info.reference_space_type,
                    create_info.pose_in_reference_space,
                )
                .is_some()
            {
                dispatch
                    .counters
                    .spaces_registered
                    .fetch_add(1, Ordering::Relaxed);
            } else {
                dispatch
                    .counters
                    .space_metadata_rejects
                    .fetch_add(1, Ordering::Relaxed);
            }
        }
    }
    result
}

unsafe extern "system" fn xr_destroy_space(space: xr::Space) -> xr::Result {
    let dispatch = ACTIVE_DISPATCH.load(Ordering::Acquire);
    if dispatch.is_null() {
        return xr::Result::ERROR_HANDLE_INVALID;
    }
    // SAFETY: dispatch is the active immutable function table.
    let dispatch = unsafe { &*dispatch };
    // SAFETY: the space handle is forwarded unchanged to its owning runtime.
    let result = unsafe { (dispatch.next_destroy_space)(space) };
    if result == xr::Result::SUCCESS {
        let _ = dispatch.spaces.remove_space(space);
    }
    result
}

unsafe extern "system" fn xr_locate_views(
    session: xr::Session,
    view_locate_info: *const xr::ViewLocateInfo,
    view_state: *mut xr::ViewState,
    view_capacity_input: u32,
    view_count_output: *mut u32,
    views: *mut xr::View,
) -> xr::Result {
    let dispatch = ACTIVE_DISPATCH.load(Ordering::Acquire);
    if dispatch.is_null() {
        return xr::Result::ERROR_HANDLE_INVALID;
    }
    // SAFETY: dispatch is the active immutable function table.
    let dispatch = unsafe { &*dispatch };
    let callback_started = Instant::now();
    // SAFETY: all OpenXR arguments are passed unchanged to the next layer.
    let result = unsafe {
        (dispatch.next_locate_views)(
            session,
            view_locate_info,
            view_state,
            view_capacity_input,
            view_count_output,
            views,
        )
    };
    if result == xr::Result::SUCCESS {
        dispatch
            .counters
            .locate_views_calls
            .fetch_add(1, Ordering::Relaxed);
        if !view_count_output.is_null() {
            // SAFETY: successful xrLocateViews writes the count output.
            let count = unsafe { *view_count_output };
            dispatch
                .counters
                .located_views
                .fetch_add(u64::from(count), Ordering::Relaxed);
        }
    }
    let added_started = Instant::now();
    // SAFETY: successful output buffers belong to the caller for this API call;
    // try_inject checks result/count/capacity before reading or updating poses.
    match unsafe {
        try_inject(
            dispatch,
            session,
            view_locate_info,
            view_state,
            view_capacity_input,
            view_count_output,
            views,
            result,
        )
    } {
        Ok(()) => {
            dispatch.counters.injected.fetch_add(1, Ordering::Relaxed);
        }
        Err(reason) => {
            dispatch.counters.fallbacks[reason as usize].fetch_add(1, Ordering::Relaxed);
        }
    }
    dispatch
        .counters
        .added_work_timing
        .record(elapsed_ns(added_started));
    dispatch
        .counters
        .callback_timing
        .record(elapsed_ns(callback_started));
    result
}

#[allow(clippy::too_many_arguments)] // Mirrors the fixed Khronos xrLocateViews ABI.
unsafe fn try_inject(
    dispatch: &InstanceDispatch,
    session: xr::Session,
    locate: *const xr::ViewLocateInfo,
    view_state: *mut xr::ViewState,
    capacity: u32,
    count: *mut u32,
    views: *mut xr::View,
    downstream_result: xr::Result,
) -> Result<(), Fallback> {
    if downstream_result != xr::Result::SUCCESS {
        return Err(Fallback::RuntimeResult);
    }
    let (Some(policy), Some(worker)) = (&dispatch.pose_policy, &dispatch.pose_worker) else {
        return Err(Fallback::Disabled);
    };
    if locate.is_null()
        || view_state.is_null()
        || count.is_null()
        || views.is_null()
        || capacity < 2
    {
        return Err(Fallback::ViewLayout);
    }
    // SAFETY: valid successful xrLocateViews arguments have readable input/state/count;
    // capacity was checked for two fully initialized output views.
    let (locate, flags, count) = unsafe { (*locate, (*view_state).view_state_flags, *count) };
    if locate.view_configuration_type != xr::ViewConfigurationType::PRIMARY_STEREO || count != 2 {
        return Err(Fallback::ViewLayout);
    }
    if !flags.contains(xr::ViewStateFlags::POSITION_VALID | xr::ViewStateFlags::ORIENTATION_VALID) {
        return Err(Fallback::RuntimePose);
    }
    let metadata = match dispatch
        .spaces
        .try_lookup(session, locate.space, locate.display_time)
    {
        Lookup::Known(metadata) => {
            dispatch
                .counters
                .locate_space_known
                .fetch_add(1, Ordering::Relaxed);
            metadata
        }
        Lookup::Busy => {
            dispatch
                .counters
                .locate_space_busy
                .fetch_add(1, Ordering::Relaxed);
            return Err(Fallback::MetadataBusy);
        }
        Lookup::InactiveSession => return Err(Fallback::Session),
        Lookup::Invalidated(_) => return Err(Fallback::Recenter),
        Lookup::Unsupported | Lookup::Poisoned | Lookup::Untrusted => {
            dispatch
                .counters
                .locate_space_rejects
                .fetch_add(1, Ordering::Relaxed);
            return Err(Fallback::Space);
        }
    };
    let converter = dispatch.time_converter.as_ref().ok_or(Fallback::Clock)?;
    let conversion_started = Instant::now();
    let converted = converter.to_monotonic_ns(locate.display_time);
    dispatch
        .counters
        .conversion_timing
        .record(elapsed_ns(conversion_started));
    let display_ns = converted.ok_or(Fallback::Clock)?;
    let now_ns = snail_local_ipc::SystemMonotonicClock
        .now()
        .map_err(|_| Fallback::Clock)?
        .as_nanos();
    let cached = worker.try_snapshot().map_err(|error| match error {
        ReadError::Busy => Fallback::SampleBusy,
        ReadError::Unavailable => Fallback::NoSample,
    })?;
    policy.admit(cached, metadata.source_space_id, now_ns, display_ns)?;
    // SAFETY: downstream initialized exactly two xr::View entries in this buffer.
    let runtime_eyes = unsafe { [(*views).pose, (*views.add(1)).pose] };
    let new_eyes = pose_math::transform_stereo_eyes(runtime_eyes, cached.update.head)
        .ok_or(Fallback::InvalidPose)?;
    // A different app thread may poll a recenter/lifecycle event while the
    // downstream converter runs. Revalidate the snapshot before committing.
    match dispatch
        .spaces
        .try_lookup(session, locate.space, locate.display_time)
    {
        Lookup::Known(current) if current == metadata => {}
        Lookup::Busy => return Err(Fallback::MetadataBusy),
        Lookup::Invalidated(_) => return Err(Fallback::Recenter),
        Lookup::InactiveSession => return Err(Fallback::Session),
        _ => return Err(Fallback::Space),
    }
    // No fallible operation remains. Only pose fields are updated; runtime FOV,
    // next chains, view count, state flags and the downstream result survive.
    // SAFETY: the two writable output entries remain exclusively owned by this
    // call until it returns; both transforms were prepared before either write.
    unsafe {
        (*views).pose = new_eyes[0];
        (*views.add(1)).pose = new_eyes[1];
    }
    dispatch
        .counters
        .pose_age_timing
        .record(display_ns.abs_diff(cached.update.pose_time_pc.as_nanos()));
    Ok(())
}

fn elapsed_ns(start: Instant) -> u64 {
    start.elapsed().as_nanos().min(u128::from(u64::MAX)) as u64
}

unsafe extern "system" fn xr_poll_event(
    instance: xr::Instance,
    event_data: *mut xr::EventDataBuffer,
) -> xr::Result {
    let dispatch = ACTIVE_DISPATCH.load(Ordering::Acquire);
    if dispatch.is_null() {
        return xr::Result::ERROR_HANDLE_INVALID;
    }
    // SAFETY: dispatch is the active immutable function table.
    let dispatch = unsafe { &*dispatch };
    // SAFETY: the event buffer is forwarded unchanged to the next layer/runtime.
    let result = unsafe { (dispatch.next_poll_event)(instance, event_data) };
    if result == xr::Result::SUCCESS && !event_data.is_null() {
        // SAFETY: a successful poll writes an event type into the caller's
        // EventDataBuffer as required by OpenXR.
        let event_type = unsafe { (*event_data).ty };
        if event_type == xr::EventDataReferenceSpaceChangePending::TYPE {
            // SAFETY: the type tag identifies the concrete event structure,
            // which fits within EventDataBuffer's storage and alignment.
            let event =
                unsafe { ptr::read(event_data.cast::<xr::EventDataReferenceSpaceChangePending>()) };
            if dispatch.spaces.observe_reference_change(
                event.session,
                event.reference_space_type,
                event.change_time,
            ) {
                dispatch
                    .counters
                    .reference_space_change_events
                    .fetch_add(1, Ordering::Relaxed);
            }
        } else if event_type == xr::EventDataSessionStateChanged::TYPE {
            // SAFETY: the runtime's type tag selects a fitting, aligned event;
            // read copies it and the application's buffer is left untouched.
            let event = unsafe { ptr::read(event_data.cast::<xr::EventDataSessionStateChanged>()) };
            dispatch
                .spaces
                .observe_session_state(event.session, event.state);
        }
    }
    result
}

unsafe extern "system" fn xr_end_frame(
    session: xr::Session,
    frame_end_info: *const xr::FrameEndInfo,
) -> xr::Result {
    let dispatch = ACTIVE_DISPATCH.load(Ordering::Acquire);
    if dispatch.is_null() {
        return xr::Result::ERROR_HANDLE_INVALID;
    }
    // SAFETY: dispatch is the active immutable function table.
    let dispatch = unsafe { &*dispatch };
    let layer_count = if frame_end_info.is_null() {
        None
    } else {
        // SAFETY: valid xrEndFrame callers supply a readable FrameEndInfo.
        Some(unsafe { (*frame_end_info).layer_count })
    };
    // SAFETY: command arguments are passed unchanged to the next layer.
    let result = unsafe { (dispatch.next_end_frame)(session, frame_end_info) };
    if result == xr::Result::SUCCESS {
        // SAFETY: successful downstream validation and the application's input
        // lifetime cover this synchronous, bounded metadata-only observation.
        unsafe { dispatch.projection.observe(session, frame_end_info) };
        dispatch
            .counters
            .end_frame_calls
            .fetch_add(1, Ordering::Relaxed);
        if let Some(layer_count) = layer_count {
            dispatch
                .counters
                .submitted_layers
                .fetch_add(u64::from(layer_count), Ordering::Relaxed);
        }
    }
    result
}

unsafe extern "system" fn xr_destroy_instance(instance: xr::Instance) -> xr::Result {
    let dispatch = ACTIVE_DISPATCH.load(Ordering::Acquire);
    if dispatch.is_null() {
        return xr::Result::ERROR_HANDLE_INVALID;
    }
    // SAFETY: dispatch is the active immutable function table and remains alive
    // until the downstream destroy call returns.
    let dispatch_ref = unsafe { &*dispatch };
    // SAFETY: instance is forwarded unchanged to the owning next layer.
    let result = unsafe { (dispatch_ref.next_destroy_instance)(instance) };
    if result == xr::Result::SUCCESS
        && ACTIVE_DISPATCH
            .compare_exchange(
                dispatch,
                ptr::null_mut(),
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
    {
        // SAFETY: compare_exchange removed the only published pointer and the
        // application's synchronized instance/session lifecycle has ended.
        let mut owned_dispatch = unsafe { Box::from_raw(dispatch) };
        if let Some(worker) = &mut owned_dispatch.pose_worker {
            worker.stop();
            let _ = writeln!(
                std::io::stderr().lock(),
                "SnailXR pose IPC: {}",
                worker.report()
            );
        }
        let counters = &owned_dispatch.counters;
        let _ = writeln!(
            std::io::stderr().lock(),
            "SnailXR projection metadata: {}",
            owned_dispatch.projection.report()
        );
        let _ = writeln!(
            std::io::stderr().lock(),
            "SnailXR OpenXR layer: sessions={}/{}, locate_views_calls={}, located_views={}, end_frames={}, submitted_layers={}, spaces_registered={}, space_metadata_rejects={}, reference_space_change_events={}, locate_space_known={}, locate_space_rejects={}, locate_space_busy={}",
            counters.sessions_created.load(Ordering::Relaxed),
            counters.sessions_destroyed.load(Ordering::Relaxed),
            counters.locate_views_calls.load(Ordering::Relaxed),
            counters.located_views.load(Ordering::Relaxed),
            counters.end_frame_calls.load(Ordering::Relaxed),
            counters.submitted_layers.load(Ordering::Relaxed),
            counters.spaces_registered.load(Ordering::Relaxed),
            counters.space_metadata_rejects.load(Ordering::Relaxed),
            counters.reference_space_change_events.load(Ordering::Relaxed),
            counters.locate_space_known.load(Ordering::Relaxed),
            counters.locate_space_rejects.load(Ordering::Relaxed),
            counters.locate_space_busy.load(Ordering::Relaxed),
        );
        let fallbacks = counters
            .fallbacks
            .each_ref()
            .map(|counter| counter.load(Ordering::Relaxed));
        let _ = writeln!(std::io::stderr().lock(), "SnailXR pose injection: injected={} fallbacks={fallbacks:?}; callback=[{}] added_work=[{}] conversion=[{}] pose_display_skew=[{}]", counters.injected.load(Ordering::Relaxed), counters.callback_timing.report(), counters.added_work_timing.report(), counters.conversion_timing.report(), counters.pose_age_timing.report());
    }
    result
}

fn erase_proc<T: Copy>(function: T) -> xr::pfn::VoidFunction {
    assert_eq!(size_of::<T>(), size_of::<xr::pfn::VoidFunction>());
    // SAFETY: OpenXR command pointers share the platform C function-pointer
    // representation; the queried name selects the matching typed signature.
    unsafe { transmute_copy(&function) }
}
