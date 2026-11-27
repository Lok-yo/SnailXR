//! `IVRClientCore_003` / `IVRClientCore_002` implementation.

use std::ffi::{c_char, c_void, CStr};

use crate::abi::*;
use crate::interfaces::{c_str_opt, get_generic_interface, is_supported_interface, CxxObject};
use crate::state::{get_or_init_global_state, is_hmd_present_probe, shutdown_global_state};

#[repr(C)]
pub struct IVRClientCoreVtable {
    pub init: unsafe extern "C" fn(*mut c_void, EVRApplicationType, *const c_char) -> EVRInitError,
    pub cleanup: unsafe extern "C" fn(*mut c_void),
    pub is_interface_version_valid:
        unsafe extern "C" fn(*mut c_void, *const c_char) -> EVRInitError,
    pub get_generic_interface:
        unsafe extern "C" fn(*mut c_void, *const c_char, *mut EVRInitError) -> *mut c_void,
    pub is_hmd_present: unsafe extern "C" fn(*mut c_void) -> bool,
    pub get_english_string_for_hmd_error:
        unsafe extern "C" fn(*mut c_void, EVRInitError) -> *const c_char,
    pub get_id_for_vr_init_error: unsafe extern "C" fn(*mut c_void, EVRInitError) -> *const c_char,
}

unsafe extern "C" fn init(
    _this: *mut c_void,
    app_type: EVRApplicationType,
    _startup_info: *const c_char,
) -> EVRInitError {
    if !is_hmd_present_probe() && app_type == VRApplication_Scene {
        return VRInitError_Init_HmdNotFound;
    }
    let _state = get_or_init_global_state(app_type);
    VRInitError_None
}

unsafe extern "C" fn cleanup(_this: *mut c_void) {
    shutdown_global_state();
}

unsafe extern "C" fn is_interface_version_valid(
    _this: *mut c_void,
    name_and_version: *const c_char,
) -> EVRInitError {
    // SAFETY: caller supplies NUL-terminated interface identifier.
    let Some(name) = (unsafe { c_str_opt(name_and_version) }) else {
        return VRInitError_Init_InvalidInterface;
    };
    if is_supported_interface(name) {
        VRInitError_None
    } else {
        VRInitError_Init_InterfaceNotFound
    }
}

unsafe extern "C" fn get_generic_interface_fn(
    _this: *mut c_void,
    name_and_version: *const c_char,
    pe_error: *mut EVRInitError,
) -> *mut c_void {
    // SAFETY: caller supplies NUL-terminated interface identifier.
    let name = unsafe { c_str_opt(name_and_version) };
    let res = match name {
        Some(n) => get_generic_interface(n),
        None => Err(VRInitError_Init_InvalidInterface),
    };
    match res {
        Ok(ptr) => {
            if !pe_error.is_null() {
                // SAFETY: pe_error is valid out-pointer from caller.
                unsafe { *pe_error = VRInitError_None };
            }
            ptr
        }
        Err(err) => {
            if !pe_error.is_null() {
                // SAFETY: pe_error is valid out-pointer from caller.
                unsafe { *pe_error = err };
            }
            std::ptr::null_mut()
        }
    }
}

unsafe extern "C" fn is_hmd_present(_this: *mut c_void) -> bool {
    is_hmd_present_probe()
}

pub fn init_error_symbol(err: EVRInitError) -> &'static CStr {
    match err {
        VRInitError_None => c"VRInitError_None",
        VRInitError_Init_InterfaceNotFound => c"VRInitError_Init_InterfaceNotFound",
        VRInitError_Init_InvalidInterface => c"VRInitError_Init_InvalidInterface",
        VRInitError_Init_HmdNotFound => c"VRInitError_Init_HmdNotFound",
        VRInitError_Init_NotInitialized => c"VRInitError_Init_NotInitialized",
        VRInitError_Init_InvalidApplicationType => c"VRInitError_Init_InvalidApplicationType",
        _ => c"VRInitError_Unknown",
    }
}

pub fn init_error_english(err: EVRInitError) -> &'static CStr {
    match err {
        VRInitError_None => c"No Error",
        VRInitError_Init_InterfaceNotFound => c"Interface Not Found",
        VRInitError_Init_InvalidInterface => c"Invalid Interface",
        VRInitError_Init_HmdNotFound => c"Headset Not Found",
        VRInitError_Init_NotInitialized => c"Not Initialized",
        _ => c"Unknown OpenVR Initialization Error",
    }
}

unsafe extern "C" fn get_english_string_for_hmd_error(
    _this: *mut c_void,
    err: EVRInitError,
) -> *const c_char {
    init_error_english(err).as_ptr()
}

unsafe extern "C" fn get_id_for_vr_init_error(
    _this: *mut c_void,
    err: EVRInitError,
) -> *const c_char {
    init_error_symbol(err).as_ptr()
}

static VTABLE: IVRClientCoreVtable = IVRClientCoreVtable {
    init,
    cleanup,
    is_interface_version_valid,
    get_generic_interface: get_generic_interface_fn,
    is_hmd_present,
    get_english_string_for_hmd_error,
    get_id_for_vr_init_error,
};

static INSTANCE: CxxObject<IVRClientCoreVtable> = CxxObject { vtable: &VTABLE };

pub fn get_cxx() -> *mut c_void {
    (&INSTANCE as *const CxxObject<IVRClientCoreVtable>)
        .cast_mut()
        .cast()
}
