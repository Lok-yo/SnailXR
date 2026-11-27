//! Version-accurate Linux x86_64 C++ vtables (`IVR*`) and flat C tables (`FnTable:IVR*`).

pub mod client_core;
pub mod compositor;
pub mod input;
pub mod stubs;
pub mod system;

use std::ffi::{c_char, c_void, CStr};

use crate::abi::*;

/// Fallback value returned if an OpenVR method is invoked after shutdown.
pub trait ZeroDefault {
    fn zero() -> Self;
}

impl<T> ZeroDefault for *const T {
    fn zero() -> Self {
        std::ptr::null()
    }
}

impl<T> ZeroDefault for *mut T {
    fn zero() -> Self {
        std::ptr::null_mut()
    }
}

macro_rules! impl_zero_default {
    ($($ty:ty),* $(,)?) => {
        $(
            impl ZeroDefault for $ty {
                fn zero() -> Self {
                    Default::default()
                }
            }
        )*
    };
}

impl_zero_default!(
    (),
    bool,
    u16,
    u32,
    i32,
    u64,
    i64,
    f32,
    f64,
    HmdMatrix34_t,
    HmdMatrix44_t,
    HmdColor_t,
    HiddenAreaMesh_t,
    DistortionCoordinates_t,
);

/// Non-owning wrapper pointing to a static vtable matching C++ Itanium single-inheritance object layout.
#[repr(C)]
pub struct CxxObject<V: 'static> {
    pub vtable: &'static V,
}

// SAFETY: Static OpenVR vtables contain only immutable function pointers (`fn`).
unsafe impl<V: 'static> Sync for CxxObject<V> {}

pub(crate) fn write_c_str_out(dst: *mut c_char, cap: u32, s: &str) -> u32 {
    let bytes = s.as_bytes();
    let required = (bytes.len() + 1) as u32;
    if !dst.is_null() && cap > 0 {
        if cap >= required {
            // SAFETY: caller guarantees `dst` has at least `cap >= required` writable bytes.
            unsafe {
                std::ptr::copy_nonoverlapping(bytes.as_ptr().cast::<c_char>(), dst, bytes.len());
                *dst.add(bytes.len()) = 0;
            }
        } else {
            // SAFETY: `cap >= 1`, write NUL terminator cleanly when buffer too small.
            unsafe { *dst = 0 };
        }
    }
    required
}

/// Converts a nullable C string pointer into `&str` if non-null and valid UTF-8.
///
/// # Safety
/// If `ptr` is non-null, it must point to a valid NUL-terminated C string remaining readable for `'a`.
pub unsafe fn c_str_opt<'a>(ptr: *const c_char) -> Option<&'a str> {
    if ptr.is_null() {
        None
    } else {
        // SAFETY: caller guarantees valid NUL-terminated C string pointer.
        unsafe { CStr::from_ptr(ptr) }.to_str().ok()
    }
}

/// Generates paired `cxx::foo(_this, ...)` and `fntbl::foo(...)` wrappers delegating to one Rust fn.
#[macro_export]
macro_rules! vr_methods {
    (
        $(
            fn $name:ident($state:ident : &VrClientState $(, $arg:ident : $aty:ty)*) -> $ret:ty $body:block
        )*
    ) => {
        #[allow(clippy::too_many_arguments)]
        pub(crate) mod impls {
            use super::*;
            $(
                #[inline]
                pub(crate) fn $name($state: &VrClientState $(, $arg: $aty)*) -> $ret $body
            )*
        }
        #[allow(clippy::too_many_arguments)]
        pub(crate) mod cxx {
            use super::*;
            $(
                pub(crate) unsafe extern "C" fn $name(_this: *mut std::ffi::c_void $(, $arg: $aty)*) -> $ret {
                    let Some($state) = $crate::state::peek_global_state() else {
                        return $crate::interfaces::ZeroDefault::zero();
                    };
                    impls::$name(&$state $(, $arg)*)
                }
            )*
        }
        #[allow(clippy::too_many_arguments)]
        pub(crate) mod fn_tbl {
            use super::*;
            $(
                pub(crate) unsafe extern "C" fn $name($($arg: $aty),*) -> $ret {
                    let Some($state) = $crate::state::peek_global_state() else {
                        return $crate::interfaces::ZeroDefault::zero();
                    };
                    impls::$name(&$state $(, $arg)*)
                }
            )*
        }
    };
}

/// Defines paired C++ `VTable` (with `this: *mut c_void`) and flat C `FnTable` (no `this`).
#[macro_export]
macro_rules! def_dual_vtables {
    (
        $vname:ident, $fname:ident,
        [$($method:ident : fn($($arg:ty),*) -> $ret:ty),* $(,)?]
    ) => {
        #[repr(C)]
        pub struct $vname {
            $(pub $method: unsafe extern "C" fn(*mut std::ffi::c_void, $($arg),*) -> $ret,)*
        }
        #[repr(C)]
        pub struct $fname {
            $(pub $method: unsafe extern "C" fn($($arg),*) -> $ret,)*
        }
        impl $vname {
            pub const INIT: Self = Self {
                $($method: cxx::$method,)*
            };
        }
        impl $fname {
            pub const INIT: Self = Self {
                $($method: fn_tbl::$method,)*
            };
        }
    };
}

pub fn is_supported_interface(name: &str) -> bool {
    let bare = name.strip_prefix("FnTable:").unwrap_or(name);
    matches!(
        bare,
        "IVRClientCore_002"
            | "IVRClientCore_003"
            | "IVRSystem_019"
            | "IVRSystem_020"
            | "IVRSystem_021"
            | "IVRSystem_022"
            | "IVRSystem_023"
            | "IVRSystem_026"
            | "IVRCompositor_022"
            | "IVRCompositor_024"
            | "IVRCompositor_026"
            | "IVRCompositor_027"
            | "IVRCompositor_028"
            | "IVRCompositor_029"
            | "IVRInput_005"
            | "IVRInput_006"
            | "IVRInput_007"
            | "IVRInput_010"
            | "IVRInput_011"
            | "IVRSettings_002"
            | "IVRSettings_003"
            | "IVRChaperone_003"
            | "IVRChaperone_004"
            | "IVRApplications_006"
            | "IVRApplications_007"
            | "IVRApplications_008"
            | "IVROverlay_024"
            | "IVROverlay_025"
            | "IVROverlay_026"
            | "IVROverlay_027"
            | "IVROverlay_028"
            | "IVROverlayView_003"
            | "IVRRenderModels_005"
            | "IVRRenderModels_006"
            | "IVRExtendedDisplay_001"
            | "IVRScreenshots_001"
    )
}

fn log_unsupported_interface(name: &str) {
    static MISS_COUNT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    if std::env::var_os("SNAILXR_LOG").is_some_and(|v| v != "0")
        && MISS_COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 16
    {
        eprintln!("[snail-vrclient] unsupported interface requested: {name}");
    }
}

pub fn get_generic_interface(name: &str) -> Result<*mut c_void, EVRInitError> {
    if let Some(bare) = name.strip_prefix("FnTable:") {
        return get_fn_table(bare);
    }
    let res = match name {
        "IVRClientCore_002" | "IVRClientCore_003" => Ok(client_core::get_cxx()),
        v if v.starts_with("IVRSystem_") => system::get_cxx(v),
        v if v.starts_with("IVRCompositor_") => compositor::get_cxx(v),
        v if v.starts_with("IVRInput_") => input::get_cxx(v),
        v if v.starts_with("IVRSettings_") => stubs::get_settings_cxx(v),
        v if v.starts_with("IVRChaperone_") => stubs::get_chaperone_cxx(v),
        v if v.starts_with("IVRApplications_") => stubs::get_applications_cxx(v),
        v if v.starts_with("IVROverlayView_") => stubs::get_overlay_view_cxx(v),
        v if v.starts_with("IVROverlay_") => stubs::get_overlay_cxx(v),
        v if v.starts_with("IVRRenderModels_") => stubs::get_rendermodels_cxx(v),
        "IVRExtendedDisplay_001" => Ok(stubs::get_extended_display_cxx()),
        "IVRScreenshots_001" => Ok(stubs::get_screenshots_cxx()),
        _ => Err(VRInitError_Init_InterfaceNotFound),
    };
    if res.is_err() {
        log_unsupported_interface(name);
    }
    res
}

fn get_fn_table(bare: &str) -> Result<*mut c_void, EVRInitError> {
    let res = match bare {
        v if v.starts_with("IVRSystem_") => system::get_fn_table(v),
        v if v.starts_with("IVRCompositor_") => compositor::get_fn_table(v),
        v if v.starts_with("IVRInput_") => input::get_fn_table(v),
        v if v.starts_with("IVRSettings_") => stubs::get_settings_fn_table(v),
        v if v.starts_with("IVRChaperone_") => stubs::get_chaperone_fn_table(v),
        v if v.starts_with("IVRApplications_") => stubs::get_applications_fn_table(v),
        v if v.starts_with("IVROverlayView_") => stubs::get_overlay_view_fn_table(v),
        v if v.starts_with("IVROverlay_") => stubs::get_overlay_fn_table(v),
        v if v.starts_with("IVRRenderModels_") => stubs::get_rendermodels_fn_table(v),
        "IVRExtendedDisplay_001" => Ok(stubs::get_extended_display_fn_table()),
        "IVRScreenshots_001" => Ok(stubs::get_screenshots_fn_table()),
        _ => Err(VRInitError_Init_InterfaceNotFound),
    };
    if res.is_err() {
        log_unsupported_interface(bare);
    }
    res
}
