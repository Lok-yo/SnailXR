//! Native Linux OpenVR `vrclient.so` implementation for SnailXR.
//!
//! Exports `VRClientCoreFactory` and `HmdSystemFactory`, exposing C++ vtables (`IVR*`)
//! and C flat tables (`FnTable:IVR*`) directly over `snail-local-ipc` Canal A (Pose v2 +
//! Haptics + Touch Plus inputs) and Canal B (Vulkan DMA-BUF + sync_fd + dynamic resize).

#![allow(non_upper_case_globals, non_camel_case_types, non_snake_case)]

use std::ffi::{c_char, c_int, c_void};

pub mod abi;
pub mod actions_json;
pub mod hand_skeleton;
pub mod interfaces;
pub mod math;
pub mod overlays;
pub mod render_models;
pub mod resize_settle;
pub mod space_drag;
pub mod state;
pub mod touch_geometry;
pub mod vk_export;
pub mod worker;

use crate::abi::{EVRInitError, VRInitError_Init_InvalidInterface, VRInitError_None};
use crate::interfaces::{c_str_opt, get_generic_interface};

/// Primary OpenVR runtime entry point queried via `dlsym(..., "VRClientCoreFactory")`.
///
/// # Safety
/// Caller must pass a valid NUL-terminated ASCII `p_interface_name` pointer and, when non-null,
/// a valid writable `p_return_code` out-pointer.
#[no_mangle]
pub unsafe extern "C" fn VRClientCoreFactory(
    p_interface_name: *const c_char,
    p_return_code: *mut c_int,
) -> *mut c_void {
    // SAFETY: OpenVR loader passes NUL-terminated ASCII interface name.
    let name = unsafe { c_str_opt(p_interface_name) };
    let res: Result<*mut c_void, EVRInitError> = match name {
        Some(n) => get_generic_interface(n),
        None => Err(VRInitError_Init_InvalidInterface),
    };
    match res {
        Ok(ptr) => {
            if !p_return_code.is_null() {
                // SAFETY: caller supplied writable `int*` for `pReturnCode`.
                unsafe { *p_return_code = VRInitError_None };
            }
            ptr
        }
        Err(err) => {
            if !p_return_code.is_null() {
                // SAFETY: caller supplied writable `int*` for `pReturnCode`.
                unsafe { *p_return_code = err };
            }
            std::ptr::null_mut()
        }
    }
}

/// Legacy OpenVR runtime entry point alias.
///
/// # Safety
/// Same ABI requirements as [`VRClientCoreFactory`].
#[no_mangle]
pub unsafe extern "C" fn HmdSystemFactory(
    p_interface_name: *const c_char,
    p_return_code: *mut c_int,
) -> *mut c_void {
    // SAFETY: identical C ABI contract as `VRClientCoreFactory`.
    unsafe { VRClientCoreFactory(p_interface_name, p_return_code) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::abi::*;
    use crate::interfaces::client_core::IVRClientCoreVtable;
    use crate::interfaces::CxxObject;
    use crate::state::{get_or_init_global_state, shutdown_global_state};

    #[test]
    fn client_core_factory_exposes_supported_vtables_and_fn_tables() {
        let mut rc: c_int = -1;
        // SAFETY: static C string & writable stack `c_int`.
        let core_ptr = unsafe { VRClientCoreFactory(c"IVRClientCore_003".as_ptr(), &mut rc) };
        assert_eq!(rc, VRInitError_None);
        assert!(!core_ptr.is_null());

        // SAFETY: `core_ptr` points to `CxxObject<IVRClientCoreVtable>`.
        let core = unsafe { &*core_ptr.cast::<CxxObject<IVRClientCoreVtable>>() };
        // SAFETY: test passes valid C string.
        assert_eq!(
            unsafe {
                (core.vtable.is_interface_version_valid)(core_ptr, c"IVRSystem_022".as_ptr())
            },
            VRInitError_None
        );
        // SAFETY: test passes valid C string.
        assert_eq!(
            unsafe {
                (core.vtable.is_interface_version_valid)(
                    core_ptr,
                    c"FnTable:IVRCompositor_029".as_ptr(),
                )
            },
            VRInitError_None
        );
        // SAFETY: test passes valid C string.
        assert_eq!(
            unsafe {
                (core.vtable.is_interface_version_valid)(core_ptr, c"IVRSystem_999".as_ptr())
            },
            VRInitError_Init_InterfaceNotFound
        );

        let mut g_err: EVRInitError = -1;
        // SAFETY: test passes valid C string & out-pointer.
        let sys = unsafe {
            (core.vtable.get_generic_interface)(core_ptr, c"IVRSystem_022".as_ptr(), &mut g_err)
        };
        assert_eq!(g_err, VRInitError_None);
        assert!(!sys.is_null());

        // SAFETY: test passes valid C string & out-pointer.
        let comp_fn = unsafe {
            (core.vtable.get_generic_interface)(
                core_ptr,
                c"FnTable:IVRCompositor_028".as_ptr(),
                &mut g_err,
            )
        };
        assert_eq!(g_err, VRInitError_None);
        assert!(!comp_fn.is_null());
    }

    #[test]
    fn recommended_render_target_size_updates_live_without_restart() {
        use snail_runtime::{DynamicRenderTargetSink, RenderTargetGeometry};

        let state = get_or_init_global_state(VRApplication_Scene);
        assert!(state
            .feedback
            .apply_feedback(snail_local_ipc::ServerFrameFeedbackMsg {
                config_revision: 2,
                recommended_eye_width: 640,
                recommended_eye_height: 360,
                active_refresh_millihz: 90_000,
                released_image_id: 1,
                dropped_late_frames: 0,
                sharpness_mille: 0,
                mip_lod_bias_mille: 0,
                pace_divisor: 0,
            }));
        assert_eq!(state.feedback.recommended_eye_size(), (640, 360));

        assert!(state
            .feedback
            .apply_feedback(snail_local_ipc::ServerFrameFeedbackMsg {
                config_revision: 3,
                recommended_eye_width: 1280,
                recommended_eye_height: 720,
                active_refresh_millihz: 90_000,
                released_image_id: 2,
                dropped_late_frames: 0,
                sharpness_mille: 225,
                mip_lod_bias_mille: -195,
                pace_divisor: 0,
            }));
        assert_eq!(state.feedback.recommended_eye_size(), (1280, 720));

        let mut sink = state.render_target_sink();
        assert_eq!(sink.base_render_size(), (1280, 720));
        sink.apply_recommended_render_size(RenderTargetGeometry {
            base_width: 1280,
            base_height: 720,
            target_width: 896,
            target_height: 504,
            scale_mille: 700,
            sharpness_mille: 450,
            mip_lod_bias_mille: -390,
        });
        assert_eq!(state.feedback.recommended_eye_size(), (896, 504));
        let mut saw_setting_changed = false;
        while let Some(evt) = state.poll_next_event() {
            if evt.eventType == VREvent_SteamVRSectionSettingChanged as u32 {
                saw_setting_changed = true;
            }
        }
        assert!(saw_setting_changed);
        state.feedback.record_render_timing(9_500_000, false);
        let fb = sink.poll_render_timing().expect("timing feedback recorded");
        assert_eq!(fb.gpu_render_ns, Some(9_500_000));
        assert!(!fb.deadline_missed);
        shutdown_global_state();
    }
}
