//! `IVRSystem` implementations (`019`, `020`, `021`, `022`, `023`, `026`) + `FnTable:` variants.

#![allow(non_camel_case_types)]

use std::ffi::{c_char, c_void, CStr};

use crate::abi::*;
use crate::interfaces::{c_str_opt, write_c_str_out, CxxObject};
use crate::math::{
    apply_transform_pose, compose_projection, fov_to_raw_tangents, identity_matrix34,
};
use crate::state::VrClientState;
use crate::vk_export::select_vulkan_physical_device;
use crate::{def_dual_vtables, vr_methods};

// Define identical method implementations once for both C++ vtable (`*mut c_void` `this`) and `FnTable:`.
vr_methods! {
    fn GetRecommendedRenderTargetSize(state: &VrClientState, pnWidth: *mut u32, pnHeight: *mut u32) -> () {
        let (w, h) = state.feedback.recommended_eye_size();
        // SAFETY: caller provides writable u32 out-pointers when non-null.
        unsafe {
            if !pnWidth.is_null() {
                *pnWidth = w;
            }
            if !pnHeight.is_null() {
                *pnHeight = h;
            }
        }
    }

    fn GetProjectionMatrix(state: &VrClientState, eEye: EVREye, fNearZ: f32, fFarZ: f32) -> HmdMatrix44_t {
        let idx = usize::from(eEye == Eye_Right);
        let (l, r, t, b) = fov_to_raw_tangents(state.eye_fov_rad[idx]);
        compose_projection(l, r, t, b, fNearZ, fFarZ)
    }

    fn GetProjectionRaw(state: &VrClientState, eEye: EVREye, pfLeft: *mut f32, pfRight: *mut f32, pfTop: *mut f32, pfBottom: *mut f32) -> () {
        let idx = usize::from(eEye == Eye_Right);
        let (l, r, t, b) = fov_to_raw_tangents(state.eye_fov_rad[idx]);
        // SAFETY: caller provides non-null writable f32 out-pointers.
        unsafe {
            if !pfLeft.is_null() { *pfLeft = l; }
            if !pfRight.is_null() { *pfRight = r; }
            if !pfTop.is_null() { *pfTop = t; }
            if !pfBottom.is_null() { *pfBottom = b; }
        }
    }

    fn ComputeDistortion(_state: &VrClientState, _eEye: EVREye, fU: f32, fV: f32, pDistortionCoordinates: *mut DistortionCoordinates_t) -> bool {
        if pDistortionCoordinates.is_null() {
            return false;
        }
        // Identity mapping: Quest encoder/runtime performs panel lens correction on headset.
        // SAFETY: out-pointer verified non-null.
        unsafe {
            *pDistortionCoordinates = DistortionCoordinates_t {
                rfRed: [fU, fV],
                rfGreen: [fU, fV],
                rfBlue: [fU, fV],
            };
        }
        true
    }

    fn ComputeDistortionSet(_state: &VrClientState, _eEye: EVREye, _eChannel: EVRDistortionChannel, _bAsNDC: bool, nNumCoordinates: u32, pInput: *const DistortionCoordinate_t, pOutput: *mut DistortionCoordinate_t) -> bool {
        if nNumCoordinates == 0 || pInput.is_null() || pOutput.is_null() {
            return false;
        }
        // SAFETY: caller provides `nNumCoordinates` readable input and writable output elements.
        unsafe {
            std::ptr::copy_nonoverlapping(pInput, pOutput, nNumCoordinates as usize);
        }
        true
    }

    fn GetEyeToHeadTransform(state: &VrClientState, eEye: EVREye) -> HmdMatrix34_t {
        state.get_eye_to_head(eEye)
    }

    fn GetTimeSinceLastVsync(state: &VrClientState, pfSecondsSinceLastVsync: *mut f32, pulFrameCounter: *mut u64) -> bool {
        let fc = state.frame_index.load(std::sync::atomic::Ordering::Acquire);
        // SAFETY: optional writable out-pointers checked non-null.
        unsafe {
            if !pfSecondsSinceLastVsync.is_null() {
                *pfSecondsSinceLastVsync = 0.001;
            }
            if !pulFrameCounter.is_null() {
                *pulFrameCounter = fc;
            }
        }
        true
    }

    fn GetD3D9AdapterIndex(_state: &VrClientState) -> i32 {
        -1
    }

    fn GetDXGIOutputInfo(_state: &VrClientState, pnAdapterIndex: *mut i32) -> () {
        if !pnAdapterIndex.is_null() {
            // SAFETY: non-null caller output pointer.
            unsafe { *pnAdapterIndex = -1 };
        }
    }

    fn GetOutputDevice(_state: &VrClientState, pnDevice: *mut u64, textureType: ETextureType, pInstance: *mut c_void) -> () {
        if pnDevice.is_null() {
            return;
        }
        let val = if textureType == TextureType_Vulkan && !pInstance.is_null() {
            select_vulkan_physical_device(pInstance as usize).unwrap_or(0)
        } else {
            0
        };
        // SAFETY: non-null caller u64 pointer.
        unsafe { *pnDevice = val };
    }

    fn IsDisplayOnDesktop(_state: &VrClientState) -> bool {
        false
    }

    fn SetDisplayVisibility(_state: &VrClientState, _bIsVisibleOnDesktop: bool) -> bool {
        true
    }

    fn GetDeviceToAbsoluteTrackingPose(state: &VrClientState, eOrigin: ETrackingUniverseOrigin, _fPredictedSecondsToPhotonsFromNow: f32, pTrackedDevicePoseArray: *mut TrackedDevicePose_t, unTrackedDevicePoseArrayCount: u32) -> () {
        if pTrackedDevicePoseArray.is_null() || unTrackedDevicePoseArrayCount == 0 {
            return;
        }
        let (poses, _, seq) = state.snapshot_poses(eOrigin);
        state.log_pose_sample_periodic("GetDeviceToAbsoluteTrackingPose", seq, eOrigin, &poses);
        let count = (unTrackedDevicePoseArrayCount as usize).min(K_MAX_TRACKED_DEVICE_COUNT);
        // SAFETY: caller supplies array of `unTrackedDevicePoseArrayCount` elements.
        let slice = unsafe { std::slice::from_raw_parts_mut(pTrackedDevicePoseArray, count) };
        for (idx, dst) in slice.iter_mut().enumerate() {
            *dst = if idx < poses.len() {
                poses[idx]
            } else {
                TrackedDevicePose_t {
                    mDeviceToAbsoluteTracking: identity_matrix34(),
                    ..TrackedDevicePose_t::default()
                }
            };
        }
    }

    fn ResetSeatedZeroPose(state: &VrClientState) -> () {
        state.reset_seated_zero_pose();
    }

    fn GetSeatedZeroPoseToStandingAbsoluteTrackingPose(state: &VrClientState) -> HmdMatrix34_t {
        HmdMatrix34_t {
            m: [
                [1.0, 0.0, 0.0, 0.0],
                [0.0, 1.0, 0.0, state.seated_zero_y()],
                [0.0, 0.0, 1.0, 0.0],
            ],
        }
    }

    fn GetRawZeroPoseToStandingAbsoluteTrackingPose(_state: &VrClientState) -> HmdMatrix34_t {
        identity_matrix34()
    }

    fn GetSortedTrackedDeviceIndicesOfClass(state: &VrClientState, eTrackedDeviceClass: ETrackedDeviceClass, punTrackedDeviceIndexArray: *mut TrackedDeviceIndex_t, unTrackedDeviceIndexArrayCount: u32, _unRelativeToTrackedDeviceIndex: TrackedDeviceIndex_t) -> u32 {
        let mut matches = [0_u32; 3];
        let mut found = 0_usize;
        for idx in 0..3_u32 {
            if state.tracked_device_class(idx) == eTrackedDeviceClass && state.is_device_connected(idx) {
                matches[found] = idx;
                found += 1;
            }
        }
        if !punTrackedDeviceIndexArray.is_null() && unTrackedDeviceIndexArrayCount > 0 {
            let copy_n = found.min(unTrackedDeviceIndexArrayCount as usize);
            // SAFETY: caller array holds at least `unTrackedDeviceIndexArrayCount` entries.
            unsafe {
                std::ptr::copy_nonoverlapping(matches.as_ptr(), punTrackedDeviceIndexArray, copy_n);
            }
        }
        found as u32
    }

    fn GetTrackedDeviceActivityLevel(state: &VrClientState, unDeviceId: TrackedDeviceIndex_t) -> EDeviceActivityLevel {
        if state.is_device_connected(unDeviceId) {
            k_EDeviceActivityLevel_UserInteraction
        } else {
            k_EDeviceActivityLevel_Unknown
        }
    }

    fn ApplyTransform(_state: &VrClientState, pOutputPose: *mut TrackedDevicePose_t, pTrackedDevicePose: *const TrackedDevicePose_t, pTransform: *const HmdMatrix34_t) -> () {
        if pOutputPose.is_null() || pTrackedDevicePose.is_null() || pTransform.is_null() {
            return;
        }
        // SAFETY: all three non-null pointers point to valid caller structs.
        unsafe {
            *pOutputPose = apply_transform_pose(&*pTrackedDevicePose, &*pTransform);
        }
    }

    fn GetTrackedDeviceIndexForControllerRole(state: &VrClientState, unDeviceType: ETrackedControllerRole) -> TrackedDeviceIndex_t {
        let idx = match unDeviceType {
            TrackedControllerRole_LeftHand => 1,
            TrackedControllerRole_RightHand => 2,
            _ => return K_TRACKED_DEVICE_INDEX_INVALID,
        };
        if state.is_device_connected(idx) {
            idx
        } else {
            K_TRACKED_DEVICE_INDEX_INVALID
        }
    }

    fn GetControllerRoleForTrackedDeviceIndex(_state: &VrClientState, unDeviceIndex: TrackedDeviceIndex_t) -> ETrackedControllerRole {
        match unDeviceIndex {
            1 => TrackedControllerRole_LeftHand,
            2 => TrackedControllerRole_RightHand,
            _ => TrackedControllerRole_Invalid,
        }
    }

    fn GetTrackedDeviceClass(state: &VrClientState, unDeviceIndex: TrackedDeviceIndex_t) -> ETrackedDeviceClass {
        state.tracked_device_class(unDeviceIndex)
    }

    fn IsTrackedDeviceConnected(state: &VrClientState, unDeviceIndex: TrackedDeviceIndex_t) -> bool {
        state.is_device_connected(unDeviceIndex)
    }

    fn GetBoolTrackedDeviceProperty(state: &VrClientState, unDeviceIndex: TrackedDeviceIndex_t, prop: ETrackedDeviceProperty, pError: *mut ETrackedPropertyError) -> bool {
        match state.bool_property(unDeviceIndex, prop) {
            Ok(v) => {
                set_prop_err(pError, TrackedProp_Success);
                v
            }
            Err(e) => {
                set_prop_err(pError, e);
                false
            }
        }
    }

    fn GetFloatTrackedDeviceProperty(state: &VrClientState, unDeviceIndex: TrackedDeviceIndex_t, prop: ETrackedDeviceProperty, pError: *mut ETrackedPropertyError) -> f32 {
        match state.float_property(unDeviceIndex, prop) {
            Ok(v) => {
                set_prop_err(pError, TrackedProp_Success);
                v
            }
            Err(e) => {
                set_prop_err(pError, e);
                0.0
            }
        }
    }

    fn GetInt32TrackedDeviceProperty(state: &VrClientState, unDeviceIndex: TrackedDeviceIndex_t, prop: ETrackedDeviceProperty, pError: *mut ETrackedPropertyError) -> i32 {
        match state.int32_property(unDeviceIndex, prop) {
            Ok(v) => {
                set_prop_err(pError, TrackedProp_Success);
                v
            }
            Err(e) => {
                set_prop_err(pError, e);
                0
            }
        }
    }

    fn GetUint64TrackedDeviceProperty(state: &VrClientState, unDeviceIndex: TrackedDeviceIndex_t, prop: ETrackedDeviceProperty, pError: *mut ETrackedPropertyError) -> u64 {
        match state.uint64_property(unDeviceIndex, prop) {
            Ok(v) => {
                set_prop_err(pError, TrackedProp_Success);
                v
            }
            Err(e) => {
                set_prop_err(pError, e);
                0
            }
        }
    }

    fn GetMatrix34TrackedDeviceProperty(_state: &VrClientState, _unDeviceIndex: TrackedDeviceIndex_t, _prop: ETrackedDeviceProperty, pError: *mut ETrackedPropertyError) -> HmdMatrix34_t {
        set_prop_err(pError, TrackedProp_UnknownProperty);
        identity_matrix34()
    }

    fn GetArrayTrackedDeviceProperty(_state: &VrClientState, _unDeviceIndex: TrackedDeviceIndex_t, _prop: ETrackedDeviceProperty, _propType: PropertyTypeTag_t, _pBuffer: *mut c_void, _unBufferSize: u32, pError: *mut ETrackedPropertyError) -> u32 {
        set_prop_err(pError, TrackedProp_UnknownProperty);
        0
    }

    fn GetStringTrackedDeviceProperty(state: &VrClientState, unDeviceIndex: TrackedDeviceIndex_t, prop: ETrackedDeviceProperty, pchValue: *mut c_char, unBufferSize: u32, pError: *mut ETrackedPropertyError) -> u32 {
        match state.string_property(unDeviceIndex, prop) {
            Ok(s) => {
                let req = write_c_str_out(pchValue, unBufferSize, s);
                set_prop_err(
                    pError,
                    if !pchValue.is_null() && unBufferSize >= req {
                        TrackedProp_Success
                    } else {
                        TrackedProp_BufferTooSmall
                    },
                );
                req
            }
            Err(e) => {
                set_prop_err(pError, e);
                0
            }
        }
    }

    fn GetPropErrorNameFromEnum(_state: &VrClientState, error: ETrackedPropertyError) -> *const c_char {
        let s: &'static CStr = match error {
            TrackedProp_Success => c"TrackedProp_Success",
            TrackedProp_WrongDataType => c"TrackedProp_WrongDataType",
            TrackedProp_WrongDeviceClass => c"TrackedProp_WrongDeviceClass",
            TrackedProp_BufferTooSmall => c"TrackedProp_BufferTooSmall",
            TrackedProp_UnknownProperty => c"TrackedProp_UnknownProperty",
            TrackedProp_InvalidDevice => c"TrackedProp_InvalidDevice",
            _ => c"TrackedProp_ValueNotProvidedByDevice",
        };
        s.as_ptr()
    }

    fn PollNextEvent(state: &VrClientState, pEvent: *mut VREvent_t, uncbVREvent: u32) -> bool {
        if pEvent.is_null() || uncbVREvent == 0 {
            return false;
        }
        let Some(evt) = state.poll_next_event() else {
            return false;
        };
        let copy_len = (uncbVREvent as usize).min(std::mem::size_of::<VREvent_t>());
        // SAFETY: caller provides `uncbVREvent` writable bytes at `pEvent`.
        unsafe {
            std::ptr::copy_nonoverlapping((&evt as *const VREvent_t).cast::<u8>(), pEvent.cast::<u8>(), copy_len);
        }
        true
    }

    fn PollNextEventWithPose(state: &VrClientState, eOrigin: ETrackingUniverseOrigin, pEvent: *mut VREvent_t, uncbVREvent: u32, pTrackedDevicePose: *mut TrackedDevicePose_t) -> bool {
        if !impls::PollNextEvent(state, pEvent, uncbVREvent) {
            return false;
        }
        if !pTrackedDevicePose.is_null() && !pEvent.is_null() {
            // SAFETY: caller passed writable `TrackedDevicePose_t`.
            unsafe {
                let idx = (*pEvent).trackedDeviceIndex;
                let (poses, _, _) = state.snapshot_poses(eOrigin);
                *pTrackedDevicePose = *poses.get(idx as usize).unwrap_or(&poses[0]);
            }
        }
        true
    }

    fn PollNextEventWithPoseAndOverlays(state: &VrClientState, eOrigin: ETrackingUniverseOrigin, pEvent: *mut VREvent_t, uncbVREvent: u32, pTrackedDevicePose: *mut TrackedDevicePose_t, pulOverlayHandle: *mut VROverlayHandle_t) -> bool {
        if !pulOverlayHandle.is_null() {
            // SAFETY: out overlay handle pointer valid when non-null.
            unsafe { *pulOverlayHandle = K_INVALID_OVERLAY_HANDLE };
        }
        impls::PollNextEventWithPose(state, eOrigin, pEvent, uncbVREvent, pTrackedDevicePose)
    }

    fn GetEventTypeNameFromEnum(_state: &VrClientState, eType: EVREventType) -> *const c_char {
        match eType {
            VREvent_TrackedDeviceActivated => c"VREvent_TrackedDeviceActivated".as_ptr(),
            VREvent_TrackedDeviceDeactivated => c"VREvent_TrackedDeviceDeactivated".as_ptr(),
            VREvent_TrackedDeviceUpdated => c"VREvent_TrackedDeviceUpdated".as_ptr(),
            VREvent_IpdChanged => c"VREvent_IpdChanged".as_ptr(),
            VREvent_Quit => c"VREvent_Quit".as_ptr(),
            VREvent_SteamVRSectionSettingChanged => c"VREvent_SteamVRSectionSettingChanged".as_ptr(),
            _ => c"VREvent_Unknown".as_ptr(),
        }
    }

    fn GetHiddenAreaMesh(_state: &VrClientState, _eEye: EVREye, _meshType: EHiddenAreaMeshType) -> HiddenAreaMesh_t {
        HiddenAreaMesh_t::default()
    }

    fn GetEyeTrackedFoveationCenter(_state: &VrClientState, _pNdcLeft: *mut HmdVector2_t, _pNdcRight: *mut HmdVector2_t) -> bool {
        false
    }

    fn GetEyeTrackedFoveationCenterForProjection(_state: &VrClientState, _pProjMat: *const HmdMatrix44_t, _pNdc: *mut HmdVector2_t) -> bool {
        false
    }

    fn GetControllerState(state: &VrClientState, unControllerDeviceIndex: TrackedDeviceIndex_t, pControllerState: *mut VRControllerState001_t, unControllerStateSize: u32) -> bool {
        if pControllerState.is_null() || unControllerStateSize == 0 {
            return false;
        }
        let Some(ctrl) = state.controller_state_legacy(unControllerDeviceIndex) else {
            return false;
        };
        let n = (unControllerStateSize as usize).min(std::mem::size_of::<VRControllerState001_t>());
        // SAFETY: caller provides `unControllerStateSize` writable bytes at `pControllerState`.
        unsafe {
            std::ptr::copy_nonoverlapping((&ctrl as *const VRControllerState001_t).cast::<u8>(), pControllerState.cast::<u8>(), n);
        }
        true
    }

    fn GetControllerStateWithPose(state: &VrClientState, eOrigin: ETrackingUniverseOrigin, unControllerDeviceIndex: TrackedDeviceIndex_t, pControllerState: *mut VRControllerState001_t, unControllerStateSize: u32, pTrackedDevicePose: *mut TrackedDevicePose_t) -> bool {
        let ok = impls::GetControllerState(state, unControllerDeviceIndex, pControllerState, unControllerStateSize);
        if ok && !pTrackedDevicePose.is_null() {
            let (poses, _, _) = state.snapshot_poses(eOrigin);
            if let Some(p) = poses.get(unControllerDeviceIndex as usize) {
                // SAFETY: non-null caller pose output pointer.
                unsafe { *pTrackedDevicePose = *p };
            }
        }
        ok
    }

    fn TriggerHapticPulse(state: &VrClientState, unControllerDeviceIndex: TrackedDeviceIndex_t, _unAxisId: u32, usDurationMicroSec: u16) -> () {
        let ctrl = match unControllerDeviceIndex {
            1 => 0,
            2 => 1,
            _ => return,
        };
        state.send_haptic(ctrl, 0.0, f32::from(usDurationMicroSec) * 1e-6, 160.0, 0.75);
    }

    fn GetButtonIdNameFromEnum(_state: &VrClientState, _eButtonId: EVRButtonId) -> *const c_char {
        c"k_EButton".as_ptr()
    }

    fn GetControllerAxisTypeNameFromEnum(_state: &VrClientState, eAxisType: EVRControllerAxisType) -> *const c_char {
        match eAxisType {
            k_eControllerAxis_TrackPad => c"k_eControllerAxis_TrackPad".as_ptr(),
            k_eControllerAxis_Joystick => c"k_eControllerAxis_Joystick".as_ptr(),
            k_eControllerAxis_Trigger => c"k_eControllerAxis_Trigger".as_ptr(),
            _ => c"k_eControllerAxis_None".as_ptr(),
        }
    }

    fn IsInputAvailable(_state: &VrClientState) -> bool {
        true
    }

    fn IsSteamVRDrawingControllers(_state: &VrClientState) -> bool {
        false
    }

    fn ShouldApplicationPause(_state: &VrClientState) -> bool {
        false
    }

    fn ShouldApplicationReduceRenderingWork(_state: &VrClientState) -> bool {
        false
    }

    fn DriverDebugRequest(_state: &VrClientState, _unDeviceIndex: TrackedDeviceIndex_t, _pchRequest: *const c_char, pchResponseBuffer: *mut c_char, unResponseBufferSize: u32) -> u32 {
        write_c_str_out(pchResponseBuffer, unResponseBufferSize, "")
    }

    fn PerformFirmwareUpdate(_state: &VrClientState, _unDeviceIndex: TrackedDeviceIndex_t) -> EVRFirmwareError {
        VRFirmwareError_None
    }

    fn AcknowledgeQuit_Exiting(state: &VrClientState) -> () {
        state.push_event(VREvent_t {
            eventType: VREvent_ProcessQuit as u32,
            trackedDeviceIndex: K_TRACKED_DEVICE_INDEX_HMD,
            eventAgeSeconds: 0.0,
            data: VREvent_Data_t::default(),
        });
    }

    fn AcknowledgeQuit_UserPrompt(_state: &VrClientState) -> () {}

    fn GetAppContainerFilePaths(_state: &VrClientState, pchBuffer: *mut c_char, unBufferSize: u32) -> u32 {
        write_c_str_out(pchBuffer, unBufferSize, "")
    }

    fn GetRuntimeVersion(_state: &VrClientState) -> *const c_char {
        c"2.15.6".as_ptr()
    }

    fn SetSDKVersion(_state: &VrClientState, _nVersionMajor: u32, _nVersionMinor: u32, _nVersionBuild: u32) -> EVRInitError {
        let _ = unsafe { c_str_opt(std::ptr::null()) };
        VRInitError_None
    }
}

fn set_prop_err(pError: *mut ETrackedPropertyError, code: ETrackedPropertyError) {
    if !pError.is_null() {
        // SAFETY: caller supplies writable error output when non-null.
        unsafe { *pError = code };
    }
}

def_dual_vtables!(
    VTable019, FnTable019,
    [
        GetRecommendedRenderTargetSize: fn(*mut u32, *mut u32) -> (),
        GetProjectionMatrix: fn(EVREye, f32, f32) -> HmdMatrix44_t,
        GetProjectionRaw: fn(EVREye, *mut f32, *mut f32, *mut f32, *mut f32) -> (),
        ComputeDistortion: fn(EVREye, f32, f32, *mut DistortionCoordinates_t) -> bool,
        GetEyeToHeadTransform: fn(EVREye) -> HmdMatrix34_t,
        GetTimeSinceLastVsync: fn(*mut f32, *mut u64) -> bool,
        GetD3D9AdapterIndex: fn() -> i32,
        GetDXGIOutputInfo: fn(*mut i32) -> (),
        GetOutputDevice: fn(*mut u64, ETextureType, *mut c_void) -> (),
        IsDisplayOnDesktop: fn() -> bool,
        SetDisplayVisibility: fn(bool) -> bool,
        GetDeviceToAbsoluteTrackingPose: fn(ETrackingUniverseOrigin, f32, *mut TrackedDevicePose_t, u32) -> (),
        ResetSeatedZeroPose: fn() -> (),
        GetSeatedZeroPoseToStandingAbsoluteTrackingPose: fn() -> HmdMatrix34_t,
        GetRawZeroPoseToStandingAbsoluteTrackingPose: fn() -> HmdMatrix34_t,
        GetSortedTrackedDeviceIndicesOfClass: fn(ETrackedDeviceClass, *mut TrackedDeviceIndex_t, u32, TrackedDeviceIndex_t) -> u32,
        GetTrackedDeviceActivityLevel: fn(TrackedDeviceIndex_t) -> EDeviceActivityLevel,
        ApplyTransform: fn(*mut TrackedDevicePose_t, *const TrackedDevicePose_t, *const HmdMatrix34_t) -> (),
        GetTrackedDeviceIndexForControllerRole: fn(ETrackedControllerRole) -> TrackedDeviceIndex_t,
        GetControllerRoleForTrackedDeviceIndex: fn(TrackedDeviceIndex_t) -> ETrackedControllerRole,
        GetTrackedDeviceClass: fn(TrackedDeviceIndex_t) -> ETrackedDeviceClass,
        IsTrackedDeviceConnected: fn(TrackedDeviceIndex_t) -> bool,
        GetBoolTrackedDeviceProperty: fn(TrackedDeviceIndex_t, ETrackedDeviceProperty, *mut ETrackedPropertyError) -> bool,
        GetFloatTrackedDeviceProperty: fn(TrackedDeviceIndex_t, ETrackedDeviceProperty, *mut ETrackedPropertyError) -> f32,
        GetInt32TrackedDeviceProperty: fn(TrackedDeviceIndex_t, ETrackedDeviceProperty, *mut ETrackedPropertyError) -> i32,
        GetUint64TrackedDeviceProperty: fn(TrackedDeviceIndex_t, ETrackedDeviceProperty, *mut ETrackedPropertyError) -> u64,
        GetMatrix34TrackedDeviceProperty: fn(TrackedDeviceIndex_t, ETrackedDeviceProperty, *mut ETrackedPropertyError) -> HmdMatrix34_t,
        GetArrayTrackedDeviceProperty: fn(TrackedDeviceIndex_t, ETrackedDeviceProperty, PropertyTypeTag_t, *mut c_void, u32, *mut ETrackedPropertyError) -> u32,
        GetStringTrackedDeviceProperty: fn(TrackedDeviceIndex_t, ETrackedDeviceProperty, *mut c_char, u32, *mut ETrackedPropertyError) -> u32,
        GetPropErrorNameFromEnum: fn(ETrackedPropertyError) -> *const c_char,
        PollNextEvent: fn(*mut VREvent_t, u32) -> bool,
        PollNextEventWithPose: fn(ETrackingUniverseOrigin, *mut VREvent_t, u32, *mut TrackedDevicePose_t) -> bool,
        GetEventTypeNameFromEnum: fn(EVREventType) -> *const c_char,
        GetHiddenAreaMesh: fn(EVREye, EHiddenAreaMeshType) -> HiddenAreaMesh_t,
        GetControllerState: fn(TrackedDeviceIndex_t, *mut VRControllerState001_t, u32) -> bool,
        GetControllerStateWithPose: fn(ETrackingUniverseOrigin, TrackedDeviceIndex_t, *mut VRControllerState001_t, u32, *mut TrackedDevicePose_t) -> bool,
        TriggerHapticPulse: fn(TrackedDeviceIndex_t, u32, u16) -> (),
        GetButtonIdNameFromEnum: fn(EVRButtonId) -> *const c_char,
        GetControllerAxisTypeNameFromEnum: fn(EVRControllerAxisType) -> *const c_char,
        IsInputAvailable: fn() -> bool,
        IsSteamVRDrawingControllers: fn() -> bool,
        ShouldApplicationPause: fn() -> bool,
        ShouldApplicationReduceRenderingWork: fn() -> bool,
        DriverDebugRequest: fn(TrackedDeviceIndex_t, *const c_char, *mut c_char, u32) -> u32,
        PerformFirmwareUpdate: fn(TrackedDeviceIndex_t) -> EVRFirmwareError,
        AcknowledgeQuit_Exiting: fn() -> (),
        AcknowledgeQuit_UserPrompt: fn() -> (),
    ]
);

def_dual_vtables!(
    VTable020, FnTable020,
    [
        GetRecommendedRenderTargetSize: fn(*mut u32, *mut u32) -> (),
        GetProjectionMatrix: fn(EVREye, f32, f32) -> HmdMatrix44_t,
        GetProjectionRaw: fn(EVREye, *mut f32, *mut f32, *mut f32, *mut f32) -> (),
        ComputeDistortion: fn(EVREye, f32, f32, *mut DistortionCoordinates_t) -> bool,
        GetEyeToHeadTransform: fn(EVREye) -> HmdMatrix34_t,
        GetTimeSinceLastVsync: fn(*mut f32, *mut u64) -> bool,
        GetD3D9AdapterIndex: fn() -> i32,
        GetDXGIOutputInfo: fn(*mut i32) -> (),
        GetOutputDevice: fn(*mut u64, ETextureType, *mut c_void) -> (),
        IsDisplayOnDesktop: fn() -> bool,
        SetDisplayVisibility: fn(bool) -> bool,
        GetDeviceToAbsoluteTrackingPose: fn(ETrackingUniverseOrigin, f32, *mut TrackedDevicePose_t, u32) -> (),
        ResetSeatedZeroPose: fn() -> (),
        GetSeatedZeroPoseToStandingAbsoluteTrackingPose: fn() -> HmdMatrix34_t,
        GetRawZeroPoseToStandingAbsoluteTrackingPose: fn() -> HmdMatrix34_t,
        GetSortedTrackedDeviceIndicesOfClass: fn(ETrackedDeviceClass, *mut TrackedDeviceIndex_t, u32, TrackedDeviceIndex_t) -> u32,
        GetTrackedDeviceActivityLevel: fn(TrackedDeviceIndex_t) -> EDeviceActivityLevel,
        ApplyTransform: fn(*mut TrackedDevicePose_t, *const TrackedDevicePose_t, *const HmdMatrix34_t) -> (),
        GetTrackedDeviceIndexForControllerRole: fn(ETrackedControllerRole) -> TrackedDeviceIndex_t,
        GetControllerRoleForTrackedDeviceIndex: fn(TrackedDeviceIndex_t) -> ETrackedControllerRole,
        GetTrackedDeviceClass: fn(TrackedDeviceIndex_t) -> ETrackedDeviceClass,
        IsTrackedDeviceConnected: fn(TrackedDeviceIndex_t) -> bool,
        GetBoolTrackedDeviceProperty: fn(TrackedDeviceIndex_t, ETrackedDeviceProperty, *mut ETrackedPropertyError) -> bool,
        GetFloatTrackedDeviceProperty: fn(TrackedDeviceIndex_t, ETrackedDeviceProperty, *mut ETrackedPropertyError) -> f32,
        GetInt32TrackedDeviceProperty: fn(TrackedDeviceIndex_t, ETrackedDeviceProperty, *mut ETrackedPropertyError) -> i32,
        GetUint64TrackedDeviceProperty: fn(TrackedDeviceIndex_t, ETrackedDeviceProperty, *mut ETrackedPropertyError) -> u64,
        GetMatrix34TrackedDeviceProperty: fn(TrackedDeviceIndex_t, ETrackedDeviceProperty, *mut ETrackedPropertyError) -> HmdMatrix34_t,
        GetArrayTrackedDeviceProperty: fn(TrackedDeviceIndex_t, ETrackedDeviceProperty, PropertyTypeTag_t, *mut c_void, u32, *mut ETrackedPropertyError) -> u32,
        GetStringTrackedDeviceProperty: fn(TrackedDeviceIndex_t, ETrackedDeviceProperty, *mut c_char, u32, *mut ETrackedPropertyError) -> u32,
        GetPropErrorNameFromEnum: fn(ETrackedPropertyError) -> *const c_char,
        PollNextEvent: fn(*mut VREvent_t, u32) -> bool,
        PollNextEventWithPose: fn(ETrackingUniverseOrigin, *mut VREvent_t, u32, *mut TrackedDevicePose_t) -> bool,
        GetEventTypeNameFromEnum: fn(EVREventType) -> *const c_char,
        GetHiddenAreaMesh: fn(EVREye, EHiddenAreaMeshType) -> HiddenAreaMesh_t,
        GetControllerState: fn(TrackedDeviceIndex_t, *mut VRControllerState001_t, u32) -> bool,
        GetControllerStateWithPose: fn(ETrackingUniverseOrigin, TrackedDeviceIndex_t, *mut VRControllerState001_t, u32, *mut TrackedDevicePose_t) -> bool,
        TriggerHapticPulse: fn(TrackedDeviceIndex_t, u32, u16) -> (),
        GetButtonIdNameFromEnum: fn(EVRButtonId) -> *const c_char,
        GetControllerAxisTypeNameFromEnum: fn(EVRControllerAxisType) -> *const c_char,
        IsInputAvailable: fn() -> bool,
        IsSteamVRDrawingControllers: fn() -> bool,
        ShouldApplicationPause: fn() -> bool,
        ShouldApplicationReduceRenderingWork: fn() -> bool,
        PerformFirmwareUpdate: fn(TrackedDeviceIndex_t) -> EVRFirmwareError,
        AcknowledgeQuit_Exiting: fn() -> (),
        AcknowledgeQuit_UserPrompt: fn() -> (),
    ]
);

def_dual_vtables!(
    VTable021, FnTable021,
    [
        GetRecommendedRenderTargetSize: fn(*mut u32, *mut u32) -> (),
        GetProjectionMatrix: fn(EVREye, f32, f32) -> HmdMatrix44_t,
        GetProjectionRaw: fn(EVREye, *mut f32, *mut f32, *mut f32, *mut f32) -> (),
        ComputeDistortion: fn(EVREye, f32, f32, *mut DistortionCoordinates_t) -> bool,
        GetEyeToHeadTransform: fn(EVREye) -> HmdMatrix34_t,
        GetTimeSinceLastVsync: fn(*mut f32, *mut u64) -> bool,
        GetD3D9AdapterIndex: fn() -> i32,
        GetDXGIOutputInfo: fn(*mut i32) -> (),
        GetOutputDevice: fn(*mut u64, ETextureType, *mut c_void) -> (),
        IsDisplayOnDesktop: fn() -> bool,
        SetDisplayVisibility: fn(bool) -> bool,
        GetDeviceToAbsoluteTrackingPose: fn(ETrackingUniverseOrigin, f32, *mut TrackedDevicePose_t, u32) -> (),
        ResetSeatedZeroPose: fn() -> (),
        GetSeatedZeroPoseToStandingAbsoluteTrackingPose: fn() -> HmdMatrix34_t,
        GetRawZeroPoseToStandingAbsoluteTrackingPose: fn() -> HmdMatrix34_t,
        GetSortedTrackedDeviceIndicesOfClass: fn(ETrackedDeviceClass, *mut TrackedDeviceIndex_t, u32, TrackedDeviceIndex_t) -> u32,
        GetTrackedDeviceActivityLevel: fn(TrackedDeviceIndex_t) -> EDeviceActivityLevel,
        ApplyTransform: fn(*mut TrackedDevicePose_t, *const TrackedDevicePose_t, *const HmdMatrix34_t) -> (),
        GetTrackedDeviceIndexForControllerRole: fn(ETrackedControllerRole) -> TrackedDeviceIndex_t,
        GetControllerRoleForTrackedDeviceIndex: fn(TrackedDeviceIndex_t) -> ETrackedControllerRole,
        GetTrackedDeviceClass: fn(TrackedDeviceIndex_t) -> ETrackedDeviceClass,
        IsTrackedDeviceConnected: fn(TrackedDeviceIndex_t) -> bool,
        GetBoolTrackedDeviceProperty: fn(TrackedDeviceIndex_t, ETrackedDeviceProperty, *mut ETrackedPropertyError) -> bool,
        GetFloatTrackedDeviceProperty: fn(TrackedDeviceIndex_t, ETrackedDeviceProperty, *mut ETrackedPropertyError) -> f32,
        GetInt32TrackedDeviceProperty: fn(TrackedDeviceIndex_t, ETrackedDeviceProperty, *mut ETrackedPropertyError) -> i32,
        GetUint64TrackedDeviceProperty: fn(TrackedDeviceIndex_t, ETrackedDeviceProperty, *mut ETrackedPropertyError) -> u64,
        GetMatrix34TrackedDeviceProperty: fn(TrackedDeviceIndex_t, ETrackedDeviceProperty, *mut ETrackedPropertyError) -> HmdMatrix34_t,
        GetArrayTrackedDeviceProperty: fn(TrackedDeviceIndex_t, ETrackedDeviceProperty, PropertyTypeTag_t, *mut c_void, u32, *mut ETrackedPropertyError) -> u32,
        GetStringTrackedDeviceProperty: fn(TrackedDeviceIndex_t, ETrackedDeviceProperty, *mut c_char, u32, *mut ETrackedPropertyError) -> u32,
        GetPropErrorNameFromEnum: fn(ETrackedPropertyError) -> *const c_char,
        PollNextEvent: fn(*mut VREvent_t, u32) -> bool,
        PollNextEventWithPose: fn(ETrackingUniverseOrigin, *mut VREvent_t, u32, *mut TrackedDevicePose_t) -> bool,
        GetEventTypeNameFromEnum: fn(EVREventType) -> *const c_char,
        GetHiddenAreaMesh: fn(EVREye, EHiddenAreaMeshType) -> HiddenAreaMesh_t,
        GetControllerState: fn(TrackedDeviceIndex_t, *mut VRControllerState001_t, u32) -> bool,
        GetControllerStateWithPose: fn(ETrackingUniverseOrigin, TrackedDeviceIndex_t, *mut VRControllerState001_t, u32, *mut TrackedDevicePose_t) -> bool,
        TriggerHapticPulse: fn(TrackedDeviceIndex_t, u32, u16) -> (),
        GetButtonIdNameFromEnum: fn(EVRButtonId) -> *const c_char,
        GetControllerAxisTypeNameFromEnum: fn(EVRControllerAxisType) -> *const c_char,
        IsInputAvailable: fn() -> bool,
        IsSteamVRDrawingControllers: fn() -> bool,
        ShouldApplicationPause: fn() -> bool,
        ShouldApplicationReduceRenderingWork: fn() -> bool,
        PerformFirmwareUpdate: fn(TrackedDeviceIndex_t) -> EVRFirmwareError,
        AcknowledgeQuit_Exiting: fn() -> (),
        GetAppContainerFilePaths: fn(*mut c_char, u32) -> u32,
        GetRuntimeVersion: fn() -> *const c_char,
    ]
);

def_dual_vtables!(
    VTable022, FnTable022,
    [
        GetRecommendedRenderTargetSize: fn(*mut u32, *mut u32) -> (),
        GetProjectionMatrix: fn(EVREye, f32, f32) -> HmdMatrix44_t,
        GetProjectionRaw: fn(EVREye, *mut f32, *mut f32, *mut f32, *mut f32) -> (),
        ComputeDistortion: fn(EVREye, f32, f32, *mut DistortionCoordinates_t) -> bool,
        GetEyeToHeadTransform: fn(EVREye) -> HmdMatrix34_t,
        GetTimeSinceLastVsync: fn(*mut f32, *mut u64) -> bool,
        GetD3D9AdapterIndex: fn() -> i32,
        GetDXGIOutputInfo: fn(*mut i32) -> (),
        GetOutputDevice: fn(*mut u64, ETextureType, *mut c_void) -> (),
        IsDisplayOnDesktop: fn() -> bool,
        SetDisplayVisibility: fn(bool) -> bool,
        GetDeviceToAbsoluteTrackingPose: fn(ETrackingUniverseOrigin, f32, *mut TrackedDevicePose_t, u32) -> (),
        GetSeatedZeroPoseToStandingAbsoluteTrackingPose: fn() -> HmdMatrix34_t,
        GetRawZeroPoseToStandingAbsoluteTrackingPose: fn() -> HmdMatrix34_t,
        GetSortedTrackedDeviceIndicesOfClass: fn(ETrackedDeviceClass, *mut TrackedDeviceIndex_t, u32, TrackedDeviceIndex_t) -> u32,
        GetTrackedDeviceActivityLevel: fn(TrackedDeviceIndex_t) -> EDeviceActivityLevel,
        ApplyTransform: fn(*mut TrackedDevicePose_t, *const TrackedDevicePose_t, *const HmdMatrix34_t) -> (),
        GetTrackedDeviceIndexForControllerRole: fn(ETrackedControllerRole) -> TrackedDeviceIndex_t,
        GetControllerRoleForTrackedDeviceIndex: fn(TrackedDeviceIndex_t) -> ETrackedControllerRole,
        GetTrackedDeviceClass: fn(TrackedDeviceIndex_t) -> ETrackedDeviceClass,
        IsTrackedDeviceConnected: fn(TrackedDeviceIndex_t) -> bool,
        GetBoolTrackedDeviceProperty: fn(TrackedDeviceIndex_t, ETrackedDeviceProperty, *mut ETrackedPropertyError) -> bool,
        GetFloatTrackedDeviceProperty: fn(TrackedDeviceIndex_t, ETrackedDeviceProperty, *mut ETrackedPropertyError) -> f32,
        GetInt32TrackedDeviceProperty: fn(TrackedDeviceIndex_t, ETrackedDeviceProperty, *mut ETrackedPropertyError) -> i32,
        GetUint64TrackedDeviceProperty: fn(TrackedDeviceIndex_t, ETrackedDeviceProperty, *mut ETrackedPropertyError) -> u64,
        GetMatrix34TrackedDeviceProperty: fn(TrackedDeviceIndex_t, ETrackedDeviceProperty, *mut ETrackedPropertyError) -> HmdMatrix34_t,
        GetArrayTrackedDeviceProperty: fn(TrackedDeviceIndex_t, ETrackedDeviceProperty, PropertyTypeTag_t, *mut c_void, u32, *mut ETrackedPropertyError) -> u32,
        GetStringTrackedDeviceProperty: fn(TrackedDeviceIndex_t, ETrackedDeviceProperty, *mut c_char, u32, *mut ETrackedPropertyError) -> u32,
        GetPropErrorNameFromEnum: fn(ETrackedPropertyError) -> *const c_char,
        PollNextEvent: fn(*mut VREvent_t, u32) -> bool,
        PollNextEventWithPose: fn(ETrackingUniverseOrigin, *mut VREvent_t, u32, *mut TrackedDevicePose_t) -> bool,
        GetEventTypeNameFromEnum: fn(EVREventType) -> *const c_char,
        GetHiddenAreaMesh: fn(EVREye, EHiddenAreaMeshType) -> HiddenAreaMesh_t,
        GetControllerState: fn(TrackedDeviceIndex_t, *mut VRControllerState001_t, u32) -> bool,
        GetControllerStateWithPose: fn(ETrackingUniverseOrigin, TrackedDeviceIndex_t, *mut VRControllerState001_t, u32, *mut TrackedDevicePose_t) -> bool,
        TriggerHapticPulse: fn(TrackedDeviceIndex_t, u32, u16) -> (),
        GetButtonIdNameFromEnum: fn(EVRButtonId) -> *const c_char,
        GetControllerAxisTypeNameFromEnum: fn(EVRControllerAxisType) -> *const c_char,
        IsInputAvailable: fn() -> bool,
        IsSteamVRDrawingControllers: fn() -> bool,
        ShouldApplicationPause: fn() -> bool,
        ShouldApplicationReduceRenderingWork: fn() -> bool,
        PerformFirmwareUpdate: fn(TrackedDeviceIndex_t) -> EVRFirmwareError,
        AcknowledgeQuit_Exiting: fn() -> (),
        GetAppContainerFilePaths: fn(*mut c_char, u32) -> u32,
        GetRuntimeVersion: fn() -> *const c_char,
    ]
);

def_dual_vtables!(
    VTable023, FnTable023,
    [
        GetRecommendedRenderTargetSize: fn(*mut u32, *mut u32) -> (),
        GetProjectionMatrix: fn(EVREye, f32, f32) -> HmdMatrix44_t,
        GetProjectionRaw: fn(EVREye, *mut f32, *mut f32, *mut f32, *mut f32) -> (),
        ComputeDistortion: fn(EVREye, f32, f32, *mut DistortionCoordinates_t) -> bool,
        GetEyeToHeadTransform: fn(EVREye) -> HmdMatrix34_t,
        GetTimeSinceLastVsync: fn(*mut f32, *mut u64) -> bool,
        GetD3D9AdapterIndex: fn() -> i32,
        GetDXGIOutputInfo: fn(*mut i32) -> (),
        GetOutputDevice: fn(*mut u64, ETextureType, *mut c_void) -> (),
        IsDisplayOnDesktop: fn() -> bool,
        SetDisplayVisibility: fn(bool) -> bool,
        GetDeviceToAbsoluteTrackingPose: fn(ETrackingUniverseOrigin, f32, *mut TrackedDevicePose_t, u32) -> (),
        GetSeatedZeroPoseToStandingAbsoluteTrackingPose: fn() -> HmdMatrix34_t,
        GetRawZeroPoseToStandingAbsoluteTrackingPose: fn() -> HmdMatrix34_t,
        GetSortedTrackedDeviceIndicesOfClass: fn(ETrackedDeviceClass, *mut TrackedDeviceIndex_t, u32, TrackedDeviceIndex_t) -> u32,
        GetTrackedDeviceActivityLevel: fn(TrackedDeviceIndex_t) -> EDeviceActivityLevel,
        ApplyTransform: fn(*mut TrackedDevicePose_t, *const TrackedDevicePose_t, *const HmdMatrix34_t) -> (),
        GetTrackedDeviceIndexForControllerRole: fn(ETrackedControllerRole) -> TrackedDeviceIndex_t,
        GetControllerRoleForTrackedDeviceIndex: fn(TrackedDeviceIndex_t) -> ETrackedControllerRole,
        GetTrackedDeviceClass: fn(TrackedDeviceIndex_t) -> ETrackedDeviceClass,
        IsTrackedDeviceConnected: fn(TrackedDeviceIndex_t) -> bool,
        GetBoolTrackedDeviceProperty: fn(TrackedDeviceIndex_t, ETrackedDeviceProperty, *mut ETrackedPropertyError) -> bool,
        GetFloatTrackedDeviceProperty: fn(TrackedDeviceIndex_t, ETrackedDeviceProperty, *mut ETrackedPropertyError) -> f32,
        GetInt32TrackedDeviceProperty: fn(TrackedDeviceIndex_t, ETrackedDeviceProperty, *mut ETrackedPropertyError) -> i32,
        GetUint64TrackedDeviceProperty: fn(TrackedDeviceIndex_t, ETrackedDeviceProperty, *mut ETrackedPropertyError) -> u64,
        GetMatrix34TrackedDeviceProperty: fn(TrackedDeviceIndex_t, ETrackedDeviceProperty, *mut ETrackedPropertyError) -> HmdMatrix34_t,
        GetArrayTrackedDeviceProperty: fn(TrackedDeviceIndex_t, ETrackedDeviceProperty, PropertyTypeTag_t, *mut c_void, u32, *mut ETrackedPropertyError) -> u32,
        GetStringTrackedDeviceProperty: fn(TrackedDeviceIndex_t, ETrackedDeviceProperty, *mut c_char, u32, *mut ETrackedPropertyError) -> u32,
        GetPropErrorNameFromEnum: fn(ETrackedPropertyError) -> *const c_char,
        PollNextEvent: fn(*mut VREvent_t, u32) -> bool,
        PollNextEventWithPose: fn(ETrackingUniverseOrigin, *mut VREvent_t, u32, *mut TrackedDevicePose_t) -> bool,
        PollNextEventWithPoseAndOverlays: fn(ETrackingUniverseOrigin, *mut VREvent_t, u32, *mut TrackedDevicePose_t, *mut VROverlayHandle_t) -> bool,
        GetEventTypeNameFromEnum: fn(EVREventType) -> *const c_char,
        GetHiddenAreaMesh: fn(EVREye, EHiddenAreaMeshType) -> HiddenAreaMesh_t,
        GetControllerState: fn(TrackedDeviceIndex_t, *mut VRControllerState001_t, u32) -> bool,
        GetControllerStateWithPose: fn(ETrackingUniverseOrigin, TrackedDeviceIndex_t, *mut VRControllerState001_t, u32, *mut TrackedDevicePose_t) -> bool,
        TriggerHapticPulse: fn(TrackedDeviceIndex_t, u32, u16) -> (),
        GetButtonIdNameFromEnum: fn(EVRButtonId) -> *const c_char,
        GetControllerAxisTypeNameFromEnum: fn(EVRControllerAxisType) -> *const c_char,
        IsInputAvailable: fn() -> bool,
        IsSteamVRDrawingControllers: fn() -> bool,
        ShouldApplicationPause: fn() -> bool,
        ShouldApplicationReduceRenderingWork: fn() -> bool,
        PerformFirmwareUpdate: fn(TrackedDeviceIndex_t) -> EVRFirmwareError,
        AcknowledgeQuit_Exiting: fn() -> (),
        GetAppContainerFilePaths: fn(*mut c_char, u32) -> u32,
        GetRuntimeVersion: fn() -> *const c_char,
    ]
);

def_dual_vtables!(
    VTable026, FnTable026,
    [
        GetRecommendedRenderTargetSize: fn(*mut u32, *mut u32) -> (),
        GetProjectionMatrix: fn(EVREye, f32, f32) -> HmdMatrix44_t,
        GetProjectionRaw: fn(EVREye, *mut f32, *mut f32, *mut f32, *mut f32) -> (),
        ComputeDistortion: fn(EVREye, f32, f32, *mut DistortionCoordinates_t) -> bool,
        ComputeDistortionSet: fn(EVREye, EVRDistortionChannel, bool, u32, *const DistortionCoordinate_t, *mut DistortionCoordinate_t) -> bool,
        GetEyeToHeadTransform: fn(EVREye) -> HmdMatrix34_t,
        GetTimeSinceLastVsync: fn(*mut f32, *mut u64) -> bool,
        GetD3D9AdapterIndex: fn() -> i32,
        GetDXGIOutputInfo: fn(*mut i32) -> (),
        GetOutputDevice: fn(*mut u64, ETextureType, *mut c_void) -> (),
        IsDisplayOnDesktop: fn() -> bool,
        SetDisplayVisibility: fn(bool) -> bool,
        GetDeviceToAbsoluteTrackingPose: fn(ETrackingUniverseOrigin, f32, *mut TrackedDevicePose_t, u32) -> (),
        GetSeatedZeroPoseToStandingAbsoluteTrackingPose: fn() -> HmdMatrix34_t,
        GetRawZeroPoseToStandingAbsoluteTrackingPose: fn() -> HmdMatrix34_t,
        GetSortedTrackedDeviceIndicesOfClass: fn(ETrackedDeviceClass, *mut TrackedDeviceIndex_t, u32, TrackedDeviceIndex_t) -> u32,
        GetTrackedDeviceActivityLevel: fn(TrackedDeviceIndex_t) -> EDeviceActivityLevel,
        ApplyTransform: fn(*mut TrackedDevicePose_t, *const TrackedDevicePose_t, *const HmdMatrix34_t) -> (),
        GetTrackedDeviceIndexForControllerRole: fn(ETrackedControllerRole) -> TrackedDeviceIndex_t,
        GetControllerRoleForTrackedDeviceIndex: fn(TrackedDeviceIndex_t) -> ETrackedControllerRole,
        GetTrackedDeviceClass: fn(TrackedDeviceIndex_t) -> ETrackedDeviceClass,
        IsTrackedDeviceConnected: fn(TrackedDeviceIndex_t) -> bool,
        GetBoolTrackedDeviceProperty: fn(TrackedDeviceIndex_t, ETrackedDeviceProperty, *mut ETrackedPropertyError) -> bool,
        GetFloatTrackedDeviceProperty: fn(TrackedDeviceIndex_t, ETrackedDeviceProperty, *mut ETrackedPropertyError) -> f32,
        GetInt32TrackedDeviceProperty: fn(TrackedDeviceIndex_t, ETrackedDeviceProperty, *mut ETrackedPropertyError) -> i32,
        GetUint64TrackedDeviceProperty: fn(TrackedDeviceIndex_t, ETrackedDeviceProperty, *mut ETrackedPropertyError) -> u64,
        GetMatrix34TrackedDeviceProperty: fn(TrackedDeviceIndex_t, ETrackedDeviceProperty, *mut ETrackedPropertyError) -> HmdMatrix34_t,
        GetArrayTrackedDeviceProperty: fn(TrackedDeviceIndex_t, ETrackedDeviceProperty, PropertyTypeTag_t, *mut c_void, u32, *mut ETrackedPropertyError) -> u32,
        GetStringTrackedDeviceProperty: fn(TrackedDeviceIndex_t, ETrackedDeviceProperty, *mut c_char, u32, *mut ETrackedPropertyError) -> u32,
        GetPropErrorNameFromEnum: fn(ETrackedPropertyError) -> *const c_char,
        PollNextEvent: fn(*mut VREvent_t, u32) -> bool,
        PollNextEventWithPose: fn(ETrackingUniverseOrigin, *mut VREvent_t, u32, *mut TrackedDevicePose_t) -> bool,
        PollNextEventWithPoseAndOverlays: fn(ETrackingUniverseOrigin, *mut VREvent_t, u32, *mut TrackedDevicePose_t, *mut VROverlayHandle_t) -> bool,
        GetEventTypeNameFromEnum: fn(EVREventType) -> *const c_char,
        GetHiddenAreaMesh: fn(EVREye, EHiddenAreaMeshType) -> HiddenAreaMesh_t,
        GetEyeTrackedFoveationCenter: fn(*mut HmdVector2_t, *mut HmdVector2_t) -> bool,
        GetEyeTrackedFoveationCenterForProjection: fn(*const HmdMatrix44_t, *mut HmdVector2_t) -> bool,
        GetControllerState: fn(TrackedDeviceIndex_t, *mut VRControllerState001_t, u32) -> bool,
        GetControllerStateWithPose: fn(ETrackingUniverseOrigin, TrackedDeviceIndex_t, *mut VRControllerState001_t, u32, *mut TrackedDevicePose_t) -> bool,
        TriggerHapticPulse: fn(TrackedDeviceIndex_t, u32, u16) -> (),
        GetButtonIdNameFromEnum: fn(EVRButtonId) -> *const c_char,
        GetControllerAxisTypeNameFromEnum: fn(EVRControllerAxisType) -> *const c_char,
        IsInputAvailable: fn() -> bool,
        IsSteamVRDrawingControllers: fn() -> bool,
        ShouldApplicationPause: fn() -> bool,
        ShouldApplicationReduceRenderingWork: fn() -> bool,
        PerformFirmwareUpdate: fn(TrackedDeviceIndex_t) -> EVRFirmwareError,
        AcknowledgeQuit_Exiting: fn() -> (),
        GetAppContainerFilePaths: fn(*mut c_char, u32) -> u32,
        GetRuntimeVersion: fn() -> *const c_char,
        SetSDKVersion: fn(u32, u32, u32) -> EVRInitError,
    ]
);

static OBJ_019: CxxObject<VTable019> = CxxObject {
    vtable: &VTable019::INIT,
};
static OBJ_020: CxxObject<VTable020> = CxxObject {
    vtable: &VTable020::INIT,
};
static OBJ_021: CxxObject<VTable021> = CxxObject {
    vtable: &VTable021::INIT,
};
static OBJ_022: CxxObject<VTable022> = CxxObject {
    vtable: &VTable022::INIT,
};
static OBJ_023: CxxObject<VTable023> = CxxObject {
    vtable: &VTable023::INIT,
};
static OBJ_026: CxxObject<VTable026> = CxxObject {
    vtable: &VTable026::INIT,
};

static FN_019: FnTable019 = FnTable019::INIT;
static FN_020: FnTable020 = FnTable020::INIT;
static FN_021: FnTable021 = FnTable021::INIT;
static FN_022: FnTable022 = FnTable022::INIT;
static FN_023: FnTable023 = FnTable023::INIT;
static FN_026: FnTable026 = FnTable026::INIT;

pub fn get_cxx(name: &str) -> Result<*mut c_void, EVRInitError> {
    let ptr: *const c_void = match name {
        "IVRSystem_019" => (&OBJ_019 as *const CxxObject<VTable019>).cast(),
        "IVRSystem_020" => (&OBJ_020 as *const CxxObject<VTable020>).cast(),
        "IVRSystem_021" => (&OBJ_021 as *const CxxObject<VTable021>).cast(),
        "IVRSystem_022" => (&OBJ_022 as *const CxxObject<VTable022>).cast(),
        "IVRSystem_023" => (&OBJ_023 as *const CxxObject<VTable023>).cast(),
        "IVRSystem_026" => (&OBJ_026 as *const CxxObject<VTable026>).cast(),
        _ => return Err(VRInitError_Init_InterfaceNotFound),
    };
    Ok(ptr.cast_mut())
}

pub fn get_fn_table(name: &str) -> Result<*mut c_void, EVRInitError> {
    let ptr: *const c_void = match name {
        "IVRSystem_019" => (&FN_019 as *const FnTable019).cast(),
        "IVRSystem_020" => (&FN_020 as *const FnTable020).cast(),
        "IVRSystem_021" => (&FN_021 as *const FnTable021).cast(),
        "IVRSystem_022" => (&FN_022 as *const FnTable022).cast(),
        "IVRSystem_023" => (&FN_023 as *const FnTable023).cast(),
        "IVRSystem_026" => (&FN_026 as *const FnTable026).cast(),
        _ => return Err(VRInitError_Init_InterfaceNotFound),
    };
    Ok(ptr.cast_mut())
}
