//! `IVRInput` C++ vtables (`005`/`006`/`007`/`010`/`011`) and `FnTable:` exports.

#![allow(non_snake_case, non_camel_case_types)]

use std::ffi::{c_char, c_void};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::OnceLock;

use crate::abi::*;
use crate::actions_json::HandSide;
use crate::interfaces::{c_str_opt, write_c_str_out, CxxObject};
use crate::state::VrClientState;
use crate::{def_dual_vtables, vr_methods};

fn input_log_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var_os("SNAILXR_LOG").is_some_and(|v| v != "0"))
}

fn copy_str_to_i8_buf<const N: usize>(src: &str) -> [i8; N] {
    let mut buf = [0_i8; N];
    let max = N.saturating_sub(1);
    for (dst, &b) in buf.iter_mut().take(max).zip(src.as_bytes().iter()) {
        *dst = b as i8;
    }
    buf
}

fn self_manifest_unloaded(state: &VrClientState) -> bool {
    state
        .input
        .lock()
        .is_ok_and(|reg| !reg.is_manifest_loaded())
}

fn log_input_miss(kind: &str, name: &str, manifest_loaded: bool) {
    static MISS_COUNT: AtomicU32 = AtomicU32::new(0);
    if std::env::var_os("SNAILXR_LOG").is_some_and(|v| v != "0")
        && MISS_COUNT.fetch_add(1, Ordering::Relaxed) < 16
    {
        eprintln!(
            "[snail-vrclient] {kind} NameNotFound ({name:?}) manifest_loaded={manifest_loaded}"
        );
    }
}

vr_methods! {
    fn SetActionManifestPath(state: &VrClientState, pchActionManifestPath: *const c_char) -> EVRInputError {
        // SAFETY: caller provides NUL-terminated path pointer when non-null.
        let Some(path) = (unsafe { c_str_opt(pchActionManifestPath) }) else {
            if std::env::var_os("SNAILXR_LOG").is_some_and(|v| v != "0") {
                eprintln!("[snail-vrclient] SetActionManifestPath called with null/invalid UTF-8 ptr={pchActionManifestPath:?}");
            }
            return VRInputError_InvalidParam;
        };
        state.set_action_manifest(Path::new(path))
    }

    fn GetActionSetHandle(
        state: &VrClientState,
        pchActionSetName: *const c_char,
        pHandle: *mut VRActionSetHandle_t
    ) -> EVRInputError {
        if pHandle.is_null() {
            return VRInputError_InvalidParam;
        }
        // SAFETY: caller provides NUL-terminated name pointer.
        let Some(name) = (unsafe { c_str_opt(pchActionSetName) }) else {
            return VRInputError_InvalidParam;
        };
        if self_manifest_unloaded(state) {
            state.try_autoload_action_manifest();
        }
        let Ok(reg) = state.input.lock() else {
            return VRInputError_InvalidHandle;
        };
        if let Some(h) = reg.get_set_handle(name) {
            // SAFETY: `pHandle` non-null writable output.
            unsafe { *pHandle = h };
            VRInputError_None
        } else {
            log_input_miss("GetActionSetHandle", name, reg.is_manifest_loaded());
            // SAFETY: zero invalid output cleanly.
            unsafe { *pHandle = 0 };
            VRInputError_NameNotFound
        }
    }

    fn GetActionHandle(
        state: &VrClientState,
        pchActionName: *const c_char,
        pHandle: *mut VRActionHandle_t
    ) -> EVRInputError {
        if pHandle.is_null() {
            return VRInputError_InvalidParam;
        }
        // SAFETY: caller provides NUL-terminated name pointer.
        let Some(name) = (unsafe { c_str_opt(pchActionName) }) else {
            return VRInputError_InvalidParam;
        };
        if self_manifest_unloaded(state) {
            state.try_autoload_action_manifest();
        }
        let Ok(reg) = state.input.lock() else {
            return VRInputError_InvalidHandle;
        };
        if let Some(h) = reg.get_action_handle(name) {
            // SAFETY: `pHandle` non-null writable output.
            unsafe { *pHandle = h };
            VRInputError_None
        } else {
            log_input_miss("GetActionHandle", name, reg.is_manifest_loaded());
            // SAFETY: zero invalid output cleanly.
            unsafe { *pHandle = K_INVALID_ACTION_HANDLE };
            VRInputError_NameNotFound
        }
    }

    fn GetInputSourceHandle(
        state: &VrClientState,
        pchInputSourcePath: *const c_char,
        pHandle: *mut VRInputValueHandle_t
    ) -> EVRInputError {
        if pHandle.is_null() {
            return VRInputError_InvalidParam;
        }
        // SAFETY: caller provides NUL-terminated source path pointer.
        let Some(path) = (unsafe { c_str_opt(pchInputSourcePath) }) else {
            return VRInputError_InvalidParam;
        };
        let Ok(mut reg) = state.input.lock() else {
            return VRInputError_InvalidHandle;
        };
        let h = reg.get_input_source_handle(path);
        // SAFETY: `pHandle` non-null writable output.
        unsafe { *pHandle = h };
        VRInputError_None
    }

    fn UpdateActionState(
        state: &VrClientState,
        pSets: *mut VRActiveActionSet_t,
        unSizeOfVRSelectedActionSet_t: u32,
        unSetCount: u32
    ) -> EVRInputError {
        if unSetCount > 0
            && (pSets.is_null()
                || unSizeOfVRSelectedActionSet_t < std::mem::size_of::<VRActiveActionSet_t>() as u32)
        {
            return VRInputError_InvalidParam;
        }
        let sets = if !pSets.is_null() && unSetCount > 0 {
            // SAFETY: caller supplies array of `unSetCount` `VRActiveActionSet_t` structs.
            unsafe { std::slice::from_raw_parts(pSets, unSetCount as usize) }
        } else {
            &[]
        };
        state.update_input_actions(sets)
    }

    fn GetDigitalActionData(
        state: &VrClientState,
        action: VRActionHandle_t,
        pActionData: *mut InputDigitalActionData_t,
        unActionDataSize: u32,
        ulRestrictToDevice: VRInputValueHandle_t
    ) -> EVRInputError {
        if pActionData.is_null() || unActionDataSize < std::mem::size_of::<InputDigitalActionData_t>() as u32 {
            return VRInputError_InvalidParam;
        }
        match state.read_digital_action(action, ulRestrictToDevice) {
            Ok(data) => {
                // SAFETY: caller verified buffer size >= size_of::<InputDigitalActionData_t>().
                unsafe { *pActionData = data };
                VRInputError_None
            }
            Err(e) => e,
        }
    }

    fn GetAnalogActionData(
        state: &VrClientState,
        action: VRActionHandle_t,
        pActionData: *mut InputAnalogActionData_t,
        unActionDataSize: u32,
        ulRestrictToDevice: VRInputValueHandle_t
    ) -> EVRInputError {
        if pActionData.is_null() || unActionDataSize < std::mem::size_of::<InputAnalogActionData_t>() as u32 {
            return VRInputError_InvalidParam;
        }
        match state.read_analog_action(action, ulRestrictToDevice) {
            Ok(data) => {
                // SAFETY: caller verified buffer size >= size_of::<InputAnalogActionData_t>().
                unsafe { *pActionData = data };
                VRInputError_None
            }
            Err(e) => e,
        }
    }

    // Legacy 005 GetPoseActionData shares exact same signature as 006+ GetPoseActionDataRelativeToNow.
    fn GetPoseActionDataRelativeToNow(
        state: &VrClientState,
        action: VRActionHandle_t,
        eOrigin: ETrackingUniverseOrigin,
        fPredictedSecondsFromNow: f32,
        pActionData: *mut InputPoseActionData_t,
        unActionDataSize: u32,
        ulRestrictToDevice: VRInputValueHandle_t
    ) -> EVRInputError {
        static LOGGED: AtomicBool = AtomicBool::new(false);
        if input_log_enabled() && !LOGGED.swap(true, Ordering::Relaxed) {
            eprintln!(
                "[snail-vrclient] first GetPoseActionDataRelativeToNow action={action} origin={eOrigin} pred={fPredictedSecondsFromNow:.3} size={unActionDataSize} expected={} restrict={ulRestrictToDevice}",
                std::mem::size_of::<InputPoseActionData_t>()
            );
        }
        if pActionData.is_null() || unActionDataSize < std::mem::size_of::<InputPoseActionData_t>() as u32 {
            return VRInputError_InvalidParam;
        }
        match state.read_pose_action(action, eOrigin, ulRestrictToDevice) {
            Ok(data) => {
                // SAFETY: caller verified buffer size >= size_of::<InputPoseActionData_t>().
                unsafe { *pActionData = data };
                VRInputError_None
            }
            Err(e) => e,
        }
    }

    fn GetPoseActionDataForNextFrame(
        state: &VrClientState,
        action: VRActionHandle_t,
        eOrigin: ETrackingUniverseOrigin,
        pActionData: *mut InputPoseActionData_t,
        unActionDataSize: u32,
        ulRestrictToDevice: VRInputValueHandle_t
    ) -> EVRInputError {
        static LOGGED: AtomicBool = AtomicBool::new(false);
        if input_log_enabled() && !LOGGED.swap(true, Ordering::Relaxed) {
            eprintln!(
                "[snail-vrclient] first GetPoseActionDataForNextFrame action={action} origin={eOrigin} size={unActionDataSize} expected={} restrict={ulRestrictToDevice}",
                std::mem::size_of::<InputPoseActionData_t>()
            );
        }
        if pActionData.is_null() || unActionDataSize < std::mem::size_of::<InputPoseActionData_t>() as u32 {
            return VRInputError_InvalidParam;
        }
        match state.read_pose_action(action, eOrigin, ulRestrictToDevice) {
            Ok(data) => {
                // SAFETY: caller verified buffer size >= size_of::<InputPoseActionData_t>().
                unsafe { *pActionData = data };
                VRInputError_None
            }
            Err(e) => e,
        }
    }

    fn GetSkeletalActionData(
        state: &VrClientState,
        action: VRActionHandle_t,
        pActionData: *mut InputSkeletalActionData_t,
        unActionDataSize: u32
    ) -> EVRInputError {
        if pActionData.is_null() || unActionDataSize < std::mem::size_of::<InputSkeletalActionData_t>() as u32 {
            return VRInputError_InvalidParam;
        }
        match state.read_skeletal_action(action) {
            Ok(data) => {
                // SAFETY: caller verified output buffer size >= size_of::<InputSkeletalActionData_t>().
                unsafe { *pActionData = data };
                VRInputError_None
            }
            Err(e) => {
                // SAFETY: caller verified output buffer size >= size_of::<InputSkeletalActionData_t>().
                unsafe { *pActionData = InputSkeletalActionData_t::default() };
                e
            }
        }
    }

    fn GetDominantHand(_state: &VrClientState, peDominantHand: *mut ETrackedControllerRole) -> EVRInputError {
        if peDominantHand.is_null() {
            return VRInputError_InvalidParam;
        }
        // SAFETY: writable pointer checked non-null.
        unsafe { *peDominantHand = TrackedControllerRole_RightHand };
        VRInputError_None
    }

    fn SetDominantHand(_state: &VrClientState, _eDominantHand: ETrackedControllerRole) -> EVRInputError {
        VRInputError_None
    }

    fn GetEyeTrackingDataRelativeToNow(
        _state: &VrClientState,
        _action: VRActionHandle_t,
        _eOrigin: ETrackingUniverseOrigin,
        _fPredictedSecondsFromNow: f32,
        pEyeTrackingData: *mut VREyeTrackingData_t,
        ulEyeTrackingDataSize: u32
    ) -> EVRInputError {
        if !pEyeTrackingData.is_null() && ulEyeTrackingDataSize >= std::mem::size_of::<VREyeTrackingData_t>() as u32 {
            // SAFETY: caller provided writable buffer.
            unsafe { *pEyeTrackingData = VREyeTrackingData_t::default() };
        }
        VRInputError_NoData
    }

    fn GetEyeTrackingDataForNextFrame(
        _state: &VrClientState,
        _action: VRActionHandle_t,
        _eOrigin: ETrackingUniverseOrigin,
        pEyeTrackingData: *mut VREyeTrackingData_t,
        ulEyeTrackingDataSize: u32
    ) -> EVRInputError {
        if !pEyeTrackingData.is_null() && ulEyeTrackingDataSize >= std::mem::size_of::<VREyeTrackingData_t>() as u32 {
            // SAFETY: caller provided writable buffer.
            unsafe { *pEyeTrackingData = VREyeTrackingData_t::default() };
        }
        VRInputError_NoData
    }

    fn GetBoneCount(state: &VrClientState, action: VRActionHandle_t, pBoneCount: *mut u32) -> EVRInputError {
        if pBoneCount.is_null() {
            return VRInputError_InvalidParam;
        }
        match state.skeletal_hand_for_action(action) {
            Ok(_) => {
                // SAFETY: writable u32 pointer checked non-null.
                unsafe { *pBoneCount = crate::actions_json::SKELETON_BONE_COUNT as u32 };
                VRInputError_None
            }
            Err(e) => {
                // SAFETY: writable u32 pointer checked non-null.
                unsafe { *pBoneCount = 0 };
                e
            }
        }
    }

    fn GetBoneHierarchy(
        state: &VrClientState,
        action: VRActionHandle_t,
        pParentIndices: *mut BoneIndex_t,
        unIndexArayCount: u32
    ) -> EVRInputError {
        if pParentIndices.is_null() {
            return VRInputError_InvalidParam;
        }
        if let Err(e) = state.skeletal_hand_for_action(action) {
            return e;
        }
        if (unIndexArayCount as usize) < crate::actions_json::SKELETON_BONE_COUNT {
            return VRInputError_BufferTooSmall;
        }
        // SAFETY: caller verified `pParentIndices` has at least `SKELETON_BONE_COUNT` writable elements.
        unsafe {
            std::ptr::copy_nonoverlapping(
                crate::actions_json::SKELETON_BONE_PARENTS.as_ptr(),
                pParentIndices,
                crate::actions_json::SKELETON_BONE_COUNT,
            );
        }
        VRInputError_None
    }

    fn GetBoneName(
        state: &VrClientState,
        action: VRActionHandle_t,
        nBoneIndex: BoneIndex_t,
        pchBoneName: *mut c_char,
        unNameBufferSize: u32
    ) -> EVRInputError {
        let (side, _, _) = match state.skeletal_hand_for_action(action) {
            Ok(info) => info,
            Err(e) => {
                write_c_str_out(pchBoneName, unNameBufferSize, "");
                return e;
            }
        };
        let Some(name) = crate::actions_json::skeleton_bone_name(nBoneIndex, side) else {
            write_c_str_out(pchBoneName, unNameBufferSize, "");
            return VRInputError_InvalidParam;
        };
        let req = write_c_str_out(pchBoneName, unNameBufferSize, name);
        if unNameBufferSize < req {
            VRInputError_BufferTooSmall
        } else {
            VRInputError_None
        }
    }

    fn GetSkeletalReferenceTransforms(
        state: &VrClientState,
        action: VRActionHandle_t,
        eTransformSpace: EVRSkeletalTransformSpace,
        eReferencePose: EVRSkeletalReferencePose,
        pTransformArray: *mut VRBoneTransform_t,
        unTransformArrayCount: u32
    ) -> EVRInputError {
        if pTransformArray.is_null() {
            return VRInputError_InvalidParam;
        }
        // SAFETY: caller provides `unTransformArrayCount` writable `VRBoneTransform_t` elements.
        let out = unsafe {
            std::slice::from_raw_parts_mut(pTransformArray, unTransformArrayCount as usize)
        };
        match state.read_skeletal_reference_transforms(action, eTransformSpace, eReferencePose, out) {
            Ok(()) => VRInputError_None,
            Err(e) => e,
        }
    }

    fn GetSkeletalTrackingLevel(
        _state: &VrClientState,
        _action: VRActionHandle_t,
        pSkeletalTrackingLevel: *mut EVRSkeletalTrackingLevel
    ) -> EVRInputError {
        if !pSkeletalTrackingLevel.is_null() {
            // SAFETY: writable tracking level output.
            unsafe { *pSkeletalTrackingLevel = VRSkeletalTracking_Estimated };
        }
        VRInputError_None
    }

    fn GetSkeletalBoneData(
        state: &VrClientState,
        action: VRActionHandle_t,
        eTransformSpace: EVRSkeletalTransformSpace,
        _eMotionRange: EVRSkeletalMotionRange,
        pTransformArray: *mut VRBoneTransform_t,
        unTransformArrayCount: u32
    ) -> EVRInputError {
        if pTransformArray.is_null() {
            return VRInputError_InvalidParam;
        }
        // SAFETY: caller provides `unTransformArrayCount` writable `VRBoneTransform_t` elements.
        let out = unsafe {
            std::slice::from_raw_parts_mut(pTransformArray, unTransformArrayCount as usize)
        };
        match state.read_skeletal_bone_data(action, eTransformSpace, out) {
            Ok(()) => VRInputError_None,
            Err(e) => e,
        }
    }

    fn GetSkeletalSummaryData(
        state: &VrClientState,
        action: VRActionHandle_t,
        _eSummaryType: EVRSummaryType,
        pSkeletalSummaryData: *mut VRSkeletalSummaryData_t
    ) -> EVRInputError {
        if pSkeletalSummaryData.is_null() {
            return VRInputError_InvalidParam;
        }
        match state.read_skeletal_summary(action) {
            Ok(data) => {
                // SAFETY: writable summary pointer checked non-null.
                unsafe { *pSkeletalSummaryData = data };
                VRInputError_None
            }
            Err(e) => {
                // SAFETY: writable summary pointer checked non-null.
                unsafe { *pSkeletalSummaryData = VRSkeletalSummaryData_t::default() };
                e
            }
        }
    }

    fn GetSkeletalBoneDataCompressed(
        _state: &VrClientState,
        _action: VRActionHandle_t,
        _eMotionRange: EVRSkeletalMotionRange,
        _pvCompressedData: *mut c_void,
        _unCompressedSize: u32,
        punRequiredCompressedSize: *mut u32
    ) -> EVRInputError {
        if !punRequiredCompressedSize.is_null() {
            // SAFETY: writable required-size pointer.
            unsafe { *punRequiredCompressedSize = 0 };
        }
        VRInputError_NoData
    }

    fn DecompressSkeletalBoneData(
        _state: &VrClientState,
        _pvCompressedBuffer: *const c_void,
        _unCompressedBufferSize: u32,
        _eTransformSpace: EVRSkeletalTransformSpace,
        _pTransformArray: *mut VRBoneTransform_t,
        _unTransformArrayCount: u32
    ) -> EVRInputError {
        VRInputError_NoData
    }

    fn TriggerHapticVibrationAction(
        state: &VrClientState,
        action: VRActionHandle_t,
        fStartSecondsFromNow: f32,
        fDurationSeconds: f32,
        fFrequency: f32,
        fAmplitude: f32,
        ulRestrictToDevice: VRInputValueHandle_t
    ) -> EVRInputError {
        state.trigger_input_haptic(
            action,
            fStartSecondsFromNow,
            fDurationSeconds,
            fFrequency,
            fAmplitude,
            ulRestrictToDevice,
        )
    }

    fn GetActionOrigins(
        state: &VrClientState,
        _actionSetHandle: VRActionSetHandle_t,
        digitalActionHandle: VRActionHandle_t,
        originsOut: *mut VRInputValueHandle_t,
        originOutCount: u32
    ) -> EVRInputError {
        static LOGGED: AtomicBool = AtomicBool::new(false);
        if originsOut.is_null() || originOutCount == 0 {
            return VRInputError_None;
        }
        let Ok(reg) = state.input.lock() else {
            return VRInputError_InvalidHandle;
        };
        let Some(origins) = reg.action_origins(digitalActionHandle) else {
            return VRInputError_InvalidHandle;
        };
        if !LOGGED.load(Ordering::Relaxed) && input_log_enabled() && !LOGGED.swap(true, Ordering::Relaxed) {
            eprintln!(
                "[snail-vrclient] first GetActionOrigins action={:?} count={}",
                reg.action_name(digitalActionHandle).unwrap_or("?"),
                origins.len()
            );
        }
        // SAFETY: caller provides `originOutCount` writable `VRInputValueHandle_t` slots.
        let out = unsafe { std::slice::from_raw_parts_mut(originsOut, originOutCount as usize) };
        out.fill(0);
        for (dst, &orig) in out.iter_mut().zip(origins.iter()) {
            *dst = orig;
        }
        VRInputError_None
    }

    fn GetOriginLocalizedName(
        state: &VrClientState,
        origin: VRInputValueHandle_t,
        pchNameArray: *mut c_char,
        unNameArraySize: u32,
        _unStringSectionsToInclude: i32
    ) -> EVRInputError {
        let Ok(reg) = state.input.lock() else {
            return VRInputError_InvalidHandle;
        };
        let Some(path) = reg.source_path(origin) else {
            return VRInputError_InvalidHandle;
        };
        let req = write_c_str_out(pchNameArray, unNameArraySize, path);
        if unNameArraySize < req {
            VRInputError_BufferTooSmall
        } else {
            VRInputError_None
        }
    }

    fn GetOriginTrackedDeviceInfo(
        state: &VrClientState,
        origin: VRInputValueHandle_t,
        pOriginInfo: *mut InputOriginInfo_t,
        unOriginInfoSize: u32
    ) -> EVRInputError {
        static LOGGED: AtomicBool = AtomicBool::new(false);
        if pOriginInfo.is_null() || unOriginInfoSize < std::mem::size_of::<InputOriginInfo_t>() as u32 {
            return VRInputError_InvalidParam;
        }
        let Ok(reg) = state.input.lock() else {
            return VRInputError_InvalidHandle;
        };
        let Some((device_root, dev_idx, comp)) = reg.tracked_device_info_for_origin(origin) else {
            return VRInputError_InvalidHandle;
        };
        if !LOGGED.load(Ordering::Relaxed) && input_log_enabled() && !LOGGED.swap(true, Ordering::Relaxed) {
            eprintln!(
                "[snail-vrclient] first GetOriginTrackedDeviceInfo origin={origin} dev_idx={dev_idx} comp={comp:?}"
            );
        }
        let comp_name = copy_str_to_i8_buf::<128>(comp);
        // SAFETY: caller verified output buffer size >= size_of::<InputOriginInfo_t>().
        unsafe {
            *pOriginInfo = InputOriginInfo_t {
                devicePath: device_root,
                trackedDeviceIndex: dev_idx,
                rchRenderModelComponentName: comp_name,
            };
        }
        VRInputError_None
    }

    fn GetActionBindingInfo(
        state: &VrClientState,
        action: VRActionHandle_t,
        pOriginInfo: *mut InputBindingInfo_t,
        unBindingInfoSize: u32,
        unBindingInfoCount: u32,
        punReturnedBindingInfoCount: *mut u32
    ) -> EVRInputError {
        static LOGGED: AtomicBool = AtomicBool::new(false);
        if !punReturnedBindingInfoCount.is_null() {
            // SAFETY: writable u32 pointer.
            unsafe { *punReturnedBindingInfoCount = 0 };
        }
        if unBindingInfoCount > 0
            && (pOriginInfo.is_null()
                || unBindingInfoSize < std::mem::size_of::<InputBindingInfo_t>() as u32)
        {
            return VRInputError_InvalidParam;
        }
        let Ok(reg) = state.input.lock() else {
            return VRInputError_InvalidHandle;
        };
        let Some(infos) = reg.action_binding_infos(action) else {
            return VRInputError_InvalidHandle;
        };
        let to_copy = if pOriginInfo.is_null() || unBindingInfoCount == 0 {
            0
        } else {
            infos.len().min(unBindingInfoCount as usize)
        };
        if to_copy > 0 {
            // SAFETY: caller verified `pOriginInfo` holds at least `unBindingInfoCount` elements
            // of size >= `size_of::<InputBindingInfo_t>()`.
            let out = unsafe { std::slice::from_raw_parts_mut(pOriginInfo, to_copy) };
            for (dst, meta) in out.iter_mut().zip(infos.iter()) {
                *dst = InputBindingInfo_t {
                    rchDevicePathName: copy_str_to_i8_buf::<128>(&meta.device_path),
                    rchInputPathName: copy_str_to_i8_buf::<128>(&meta.input_path),
                    rchModeName: copy_str_to_i8_buf::<128>(&meta.mode_name),
                    rchSlotName: copy_str_to_i8_buf::<128>(&meta.slot_name),
                    rchInputSourceType: copy_str_to_i8_buf::<32>(&meta.input_source_type),
                };
            }
        }
        if !punReturnedBindingInfoCount.is_null() {
            // SAFETY: writable u32 pointer.
            unsafe { *punReturnedBindingInfoCount = to_copy as u32 };
        }
        if !LOGGED.load(Ordering::Relaxed) && input_log_enabled() && !LOGGED.swap(true, Ordering::Relaxed) {
            eprintln!(
                "[snail-vrclient] first GetActionBindingInfo action={:?} total={} returned={to_copy}",
                reg.action_name(action).unwrap_or("?"),
                infos.len()
            );
        }
        VRInputError_None
    }

    fn ShowActionOrigins(
        _state: &VrClientState,
        _actionSetHandle: VRActionSetHandle_t,
        _ulActionHandle: VRActionHandle_t
    ) -> EVRInputError {
        VRInputError_None
    }

    fn ShowBindingsForActionSet(
        _state: &VrClientState,
        _pSets: *mut VRActiveActionSet_t,
        _unSizeOfVRSelectedActionSet_t: u32,
        _unSetCount: u32,
        _originToHighlight: VRInputValueHandle_t
    ) -> EVRInputError {
        VRInputError_None
    }

    fn GetComponentStateForBinding(
        state: &VrClientState,
        pchRenderModelName: *const c_char,
        pchComponentName: *const c_char,
        pOriginInfo: *const InputBindingInfo_t,
        unBindingInfoSize: u32,
        unBindingInfoCount: u32,
        pComponentState: *mut RenderModel_ComponentState_t
    ) -> EVRInputError {
        if pComponentState.is_null() {
            return VRInputError_InvalidParam;
        }
        // SAFETY: caller string pointers when non-null are NUL-terminated.
        let out = match (unsafe { c_str_opt(pchRenderModelName) }, unsafe { c_str_opt(pchComponentName) }) {
            (Some(name), Some(comp)) => {
                if let Some((model_side, comp)) = crate::render_models::controller_component(name, comp) {
                    let binding_side = if !pOriginInfo.is_null()
                        && unBindingInfoCount > 0
                        && unBindingInfoSize >= std::mem::size_of::<InputBindingInfo_t>() as u32
                    {
                        // SAFETY: caller provided at least one `InputBindingInfo_t` entry.
                        let dev_path = unsafe { c_str_opt((*pOriginInfo).rchDevicePathName.as_ptr()) };
                        match dev_path {
                            Some(p) if p.starts_with("/user/hand/left") => Some(HandSide::Left),
                            Some(p) if p.starts_with("/user/hand/right") => Some(HandSide::Right),
                            _ => None,
                        }
                    } else {
                        None
                    };
                    let side = binding_side.unwrap_or(model_side);
                    let (_, ctrls, _) = state.snapshot_poses(TrackingUniverseStanding);
                    let ctrl = match side {
                        HandSide::Left => &ctrls[0],
                        HandSide::Right => &ctrls[1],
                    };
                    let input = crate::render_models::ControllerInput::from_touch_plus(ctrl);
                    let xf = comp.transform(&input);
                    RenderModel_ComponentState_t {
                        mTrackingToComponentRenderModel: xf,
                        mTrackingToComponentLocal: xf,
                        uProperties: crate::render_models::component_properties(comp, &input),
                    }
                } else {
                    RenderModel_ComponentState_t {
                        mTrackingToComponentRenderModel: crate::math::identity_matrix34(),
                        mTrackingToComponentLocal: crate::math::identity_matrix34(),
                        uProperties: VRComponentProperty_IsVisible | VRComponentProperty_IsStatic,
                    }
                }
            }
            _ => RenderModel_ComponentState_t {
                mTrackingToComponentRenderModel: crate::math::identity_matrix34(),
                mTrackingToComponentLocal: crate::math::identity_matrix34(),
                uProperties: VRComponentProperty_IsVisible | VRComponentProperty_IsStatic,
            },
        };
        // SAFETY: caller verified `pComponentState` non-null writable output.
        unsafe { *pComponentState = out };
        VRInputError_None
    }

    fn IsUsingLegacyInput(_state: &VrClientState) -> bool {
        false
    }

    fn OpenBindingUI(
        _state: &VrClientState,
        _pchAppKey: *const c_char,
        _ulActionSetHandle: VRActionSetHandle_t,
        _ulDeviceHandle: VRInputValueHandle_t,
        _bShowOnDesktop: bool
    ) -> EVRInputError {
        VRInputError_None
    }

    fn GetBindingVariant(
        _state: &VrClientState,
        _ulDevicePath: VRInputValueHandle_t,
        pchVariantArray: *mut c_char,
        unVariantArraySize: u32
    ) -> EVRInputError {
        write_c_str_out(pchVariantArray, unVariantArraySize, "");
        VRInputError_None
    }
}

// IVRInput_005 (v1.0.17: 18 methods)
def_dual_vtables!(
    InputVTable005,
    InputFnTable005,
    [
        SetActionManifestPath: fn(*const c_char) -> EVRInputError,
        GetActionSetHandle: fn(*const c_char, *mut VRActionSetHandle_t) -> EVRInputError,
        GetActionHandle: fn(*const c_char, *mut VRActionHandle_t) -> EVRInputError,
        GetInputSourceHandle: fn(*const c_char, *mut VRInputValueHandle_t) -> EVRInputError,
        UpdateActionState: fn(*mut VRActiveActionSet_t, u32, u32) -> EVRInputError,
        GetDigitalActionData: fn(VRActionHandle_t, *mut InputDigitalActionData_t, u32, VRInputValueHandle_t) -> EVRInputError,
        GetAnalogActionData: fn(VRActionHandle_t, *mut InputAnalogActionData_t, u32, VRInputValueHandle_t) -> EVRInputError,
        GetPoseActionDataRelativeToNow: fn(VRActionHandle_t, ETrackingUniverseOrigin, f32, *mut InputPoseActionData_t, u32, VRInputValueHandle_t) -> EVRInputError,
        GetSkeletalActionData: fn(VRActionHandle_t, *mut InputSkeletalActionData_t, u32) -> EVRInputError,
        GetSkeletalBoneData: fn(VRActionHandle_t, EVRSkeletalTransformSpace, EVRSkeletalMotionRange, *mut VRBoneTransform_t, u32) -> EVRInputError,
        GetSkeletalBoneDataCompressed: fn(VRActionHandle_t, EVRSkeletalMotionRange, *mut c_void, u32, *mut u32) -> EVRInputError,
        DecompressSkeletalBoneData: fn(*const c_void, u32, EVRSkeletalTransformSpace, *mut VRBoneTransform_t, u32) -> EVRInputError,
        TriggerHapticVibrationAction: fn(VRActionHandle_t, f32, f32, f32, f32, VRInputValueHandle_t) -> EVRInputError,
        GetActionOrigins: fn(VRActionSetHandle_t, VRActionHandle_t, *mut VRInputValueHandle_t, u32) -> EVRInputError,
        GetOriginLocalizedName: fn(VRInputValueHandle_t, *mut c_char, u32, i32) -> EVRInputError,
        GetOriginTrackedDeviceInfo: fn(VRInputValueHandle_t, *mut InputOriginInfo_t, u32) -> EVRInputError,
        ShowActionOrigins: fn(VRActionSetHandle_t, VRActionHandle_t) -> EVRInputError,
        ShowBindingsForActionSet: fn(*mut VRActiveActionSet_t, u32, u32, VRInputValueHandle_t) -> EVRInputError,
    ]
);

// IVRInput_006 (26 methods)
def_dual_vtables!(
    InputVTable006,
    InputFnTable006,
    [
        SetActionManifestPath: fn(*const c_char) -> EVRInputError,
        GetActionSetHandle: fn(*const c_char, *mut VRActionSetHandle_t) -> EVRInputError,
        GetActionHandle: fn(*const c_char, *mut VRActionHandle_t) -> EVRInputError,
        GetInputSourceHandle: fn(*const c_char, *mut VRInputValueHandle_t) -> EVRInputError,
        UpdateActionState: fn(*mut VRActiveActionSet_t, u32, u32) -> EVRInputError,
        GetDigitalActionData: fn(VRActionHandle_t, *mut InputDigitalActionData_t, u32, VRInputValueHandle_t) -> EVRInputError,
        GetAnalogActionData: fn(VRActionHandle_t, *mut InputAnalogActionData_t, u32, VRInputValueHandle_t) -> EVRInputError,
        GetPoseActionDataRelativeToNow: fn(VRActionHandle_t, ETrackingUniverseOrigin, f32, *mut InputPoseActionData_t, u32, VRInputValueHandle_t) -> EVRInputError,
        GetPoseActionDataForNextFrame: fn(VRActionHandle_t, ETrackingUniverseOrigin, *mut InputPoseActionData_t, u32, VRInputValueHandle_t) -> EVRInputError,
        GetSkeletalActionData: fn(VRActionHandle_t, *mut InputSkeletalActionData_t, u32) -> EVRInputError,
        GetBoneCount: fn(VRActionHandle_t, *mut u32) -> EVRInputError,
        GetBoneHierarchy: fn(VRActionHandle_t, *mut BoneIndex_t, u32) -> EVRInputError,
        GetBoneName: fn(VRActionHandle_t, BoneIndex_t, *mut c_char, u32) -> EVRInputError,
        GetSkeletalReferenceTransforms: fn(VRActionHandle_t, EVRSkeletalTransformSpace, EVRSkeletalReferencePose, *mut VRBoneTransform_t, u32) -> EVRInputError,
        GetSkeletalTrackingLevel: fn(VRActionHandle_t, *mut EVRSkeletalTrackingLevel) -> EVRInputError,
        GetSkeletalBoneData: fn(VRActionHandle_t, EVRSkeletalTransformSpace, EVRSkeletalMotionRange, *mut VRBoneTransform_t, u32) -> EVRInputError,
        GetSkeletalSummaryData: fn(VRActionHandle_t, EVRSummaryType, *mut VRSkeletalSummaryData_t) -> EVRInputError,
        GetSkeletalBoneDataCompressed: fn(VRActionHandle_t, EVRSkeletalMotionRange, *mut c_void, u32, *mut u32) -> EVRInputError,
        DecompressSkeletalBoneData: fn(*const c_void, u32, EVRSkeletalTransformSpace, *mut VRBoneTransform_t, u32) -> EVRInputError,
        TriggerHapticVibrationAction: fn(VRActionHandle_t, f32, f32, f32, f32, VRInputValueHandle_t) -> EVRInputError,
        GetActionOrigins: fn(VRActionSetHandle_t, VRActionHandle_t, *mut VRInputValueHandle_t, u32) -> EVRInputError,
        GetOriginLocalizedName: fn(VRInputValueHandle_t, *mut c_char, u32, i32) -> EVRInputError,
        GetOriginTrackedDeviceInfo: fn(VRInputValueHandle_t, *mut InputOriginInfo_t, u32) -> EVRInputError,
        ShowActionOrigins: fn(VRActionSetHandle_t, VRActionHandle_t) -> EVRInputError,
        ShowBindingsForActionSet: fn(*mut VRActiveActionSet_t, u32, u32, VRInputValueHandle_t) -> EVRInputError,
        IsUsingLegacyInput: fn() -> bool,
    ]
);

// IVRInput_007 (27 methods: adds GetActionBindingInfo before ShowActionOrigins)
def_dual_vtables!(
    InputVTable007,
    InputFnTable007,
    [
        SetActionManifestPath: fn(*const c_char) -> EVRInputError,
        GetActionSetHandle: fn(*const c_char, *mut VRActionSetHandle_t) -> EVRInputError,
        GetActionHandle: fn(*const c_char, *mut VRActionHandle_t) -> EVRInputError,
        GetInputSourceHandle: fn(*const c_char, *mut VRInputValueHandle_t) -> EVRInputError,
        UpdateActionState: fn(*mut VRActiveActionSet_t, u32, u32) -> EVRInputError,
        GetDigitalActionData: fn(VRActionHandle_t, *mut InputDigitalActionData_t, u32, VRInputValueHandle_t) -> EVRInputError,
        GetAnalogActionData: fn(VRActionHandle_t, *mut InputAnalogActionData_t, u32, VRInputValueHandle_t) -> EVRInputError,
        GetPoseActionDataRelativeToNow: fn(VRActionHandle_t, ETrackingUniverseOrigin, f32, *mut InputPoseActionData_t, u32, VRInputValueHandle_t) -> EVRInputError,
        GetPoseActionDataForNextFrame: fn(VRActionHandle_t, ETrackingUniverseOrigin, *mut InputPoseActionData_t, u32, VRInputValueHandle_t) -> EVRInputError,
        GetSkeletalActionData: fn(VRActionHandle_t, *mut InputSkeletalActionData_t, u32) -> EVRInputError,
        GetBoneCount: fn(VRActionHandle_t, *mut u32) -> EVRInputError,
        GetBoneHierarchy: fn(VRActionHandle_t, *mut BoneIndex_t, u32) -> EVRInputError,
        GetBoneName: fn(VRActionHandle_t, BoneIndex_t, *mut c_char, u32) -> EVRInputError,
        GetSkeletalReferenceTransforms: fn(VRActionHandle_t, EVRSkeletalTransformSpace, EVRSkeletalReferencePose, *mut VRBoneTransform_t, u32) -> EVRInputError,
        GetSkeletalTrackingLevel: fn(VRActionHandle_t, *mut EVRSkeletalTrackingLevel) -> EVRInputError,
        GetSkeletalBoneData: fn(VRActionHandle_t, EVRSkeletalTransformSpace, EVRSkeletalMotionRange, *mut VRBoneTransform_t, u32) -> EVRInputError,
        GetSkeletalSummaryData: fn(VRActionHandle_t, EVRSummaryType, *mut VRSkeletalSummaryData_t) -> EVRInputError,
        GetSkeletalBoneDataCompressed: fn(VRActionHandle_t, EVRSkeletalMotionRange, *mut c_void, u32, *mut u32) -> EVRInputError,
        DecompressSkeletalBoneData: fn(*const c_void, u32, EVRSkeletalTransformSpace, *mut VRBoneTransform_t, u32) -> EVRInputError,
        TriggerHapticVibrationAction: fn(VRActionHandle_t, f32, f32, f32, f32, VRInputValueHandle_t) -> EVRInputError,
        GetActionOrigins: fn(VRActionSetHandle_t, VRActionHandle_t, *mut VRInputValueHandle_t, u32) -> EVRInputError,
        GetOriginLocalizedName: fn(VRInputValueHandle_t, *mut c_char, u32, i32) -> EVRInputError,
        GetOriginTrackedDeviceInfo: fn(VRInputValueHandle_t, *mut InputOriginInfo_t, u32) -> EVRInputError,
        GetActionBindingInfo: fn(VRActionHandle_t, *mut InputBindingInfo_t, u32, u32, *mut u32) -> EVRInputError,
        ShowActionOrigins: fn(VRActionSetHandle_t, VRActionHandle_t) -> EVRInputError,
        ShowBindingsForActionSet: fn(*mut VRActiveActionSet_t, u32, u32, VRInputValueHandle_t) -> EVRInputError,
        IsUsingLegacyInput: fn() -> bool,
    ]
);

// IVRInput_010 (v1.10..v2.5: 32 methods)
def_dual_vtables!(
    InputVTable010,
    InputFnTable010,
    [
        SetActionManifestPath: fn(*const c_char) -> EVRInputError,
        GetActionSetHandle: fn(*const c_char, *mut VRActionSetHandle_t) -> EVRInputError,
        GetActionHandle: fn(*const c_char, *mut VRActionHandle_t) -> EVRInputError,
        GetInputSourceHandle: fn(*const c_char, *mut VRInputValueHandle_t) -> EVRInputError,
        UpdateActionState: fn(*mut VRActiveActionSet_t, u32, u32) -> EVRInputError,
        GetDigitalActionData: fn(VRActionHandle_t, *mut InputDigitalActionData_t, u32, VRInputValueHandle_t) -> EVRInputError,
        GetAnalogActionData: fn(VRActionHandle_t, *mut InputAnalogActionData_t, u32, VRInputValueHandle_t) -> EVRInputError,
        GetPoseActionDataRelativeToNow: fn(VRActionHandle_t, ETrackingUniverseOrigin, f32, *mut InputPoseActionData_t, u32, VRInputValueHandle_t) -> EVRInputError,
        GetPoseActionDataForNextFrame: fn(VRActionHandle_t, ETrackingUniverseOrigin, *mut InputPoseActionData_t, u32, VRInputValueHandle_t) -> EVRInputError,
        GetSkeletalActionData: fn(VRActionHandle_t, *mut InputSkeletalActionData_t, u32) -> EVRInputError,
        GetDominantHand: fn(*mut ETrackedControllerRole) -> EVRInputError,
        SetDominantHand: fn(ETrackedControllerRole) -> EVRInputError,
        GetBoneCount: fn(VRActionHandle_t, *mut u32) -> EVRInputError,
        GetBoneHierarchy: fn(VRActionHandle_t, *mut BoneIndex_t, u32) -> EVRInputError,
        GetBoneName: fn(VRActionHandle_t, BoneIndex_t, *mut c_char, u32) -> EVRInputError,
        GetSkeletalReferenceTransforms: fn(VRActionHandle_t, EVRSkeletalTransformSpace, EVRSkeletalReferencePose, *mut VRBoneTransform_t, u32) -> EVRInputError,
        GetSkeletalTrackingLevel: fn(VRActionHandle_t, *mut EVRSkeletalTrackingLevel) -> EVRInputError,
        GetSkeletalBoneData: fn(VRActionHandle_t, EVRSkeletalTransformSpace, EVRSkeletalMotionRange, *mut VRBoneTransform_t, u32) -> EVRInputError,
        GetSkeletalSummaryData: fn(VRActionHandle_t, EVRSummaryType, *mut VRSkeletalSummaryData_t) -> EVRInputError,
        GetSkeletalBoneDataCompressed: fn(VRActionHandle_t, EVRSkeletalMotionRange, *mut c_void, u32, *mut u32) -> EVRInputError,
        DecompressSkeletalBoneData: fn(*const c_void, u32, EVRSkeletalTransformSpace, *mut VRBoneTransform_t, u32) -> EVRInputError,
        TriggerHapticVibrationAction: fn(VRActionHandle_t, f32, f32, f32, f32, VRInputValueHandle_t) -> EVRInputError,
        GetActionOrigins: fn(VRActionSetHandle_t, VRActionHandle_t, *mut VRInputValueHandle_t, u32) -> EVRInputError,
        GetOriginLocalizedName: fn(VRInputValueHandle_t, *mut c_char, u32, i32) -> EVRInputError,
        GetOriginTrackedDeviceInfo: fn(VRInputValueHandle_t, *mut InputOriginInfo_t, u32) -> EVRInputError,
        GetActionBindingInfo: fn(VRActionHandle_t, *mut InputBindingInfo_t, u32, u32, *mut u32) -> EVRInputError,
        ShowActionOrigins: fn(VRActionSetHandle_t, VRActionHandle_t) -> EVRInputError,
        ShowBindingsForActionSet: fn(*mut VRActiveActionSet_t, u32, u32, VRInputValueHandle_t) -> EVRInputError,
        GetComponentStateForBinding: fn(*const c_char, *const c_char, *const InputBindingInfo_t, u32, u32, *mut RenderModel_ComponentState_t) -> EVRInputError,
        IsUsingLegacyInput: fn() -> bool,
        OpenBindingUI: fn(*const c_char, VRActionSetHandle_t, VRInputValueHandle_t, bool) -> EVRInputError,
        GetBindingVariant: fn(VRInputValueHandle_t, *mut c_char, u32) -> EVRInputError,
    ]
);

// IVRInput_011 (v2.15.6: 34 methods, adds GetEyeTrackingDataRelativeToNow/ForNextFrame at 12,13)
def_dual_vtables!(
    InputVTable011,
    InputFnTable011,
    [
        SetActionManifestPath: fn(*const c_char) -> EVRInputError,
        GetActionSetHandle: fn(*const c_char, *mut VRActionSetHandle_t) -> EVRInputError,
        GetActionHandle: fn(*const c_char, *mut VRActionHandle_t) -> EVRInputError,
        GetInputSourceHandle: fn(*const c_char, *mut VRInputValueHandle_t) -> EVRInputError,
        UpdateActionState: fn(*mut VRActiveActionSet_t, u32, u32) -> EVRInputError,
        GetDigitalActionData: fn(VRActionHandle_t, *mut InputDigitalActionData_t, u32, VRInputValueHandle_t) -> EVRInputError,
        GetAnalogActionData: fn(VRActionHandle_t, *mut InputAnalogActionData_t, u32, VRInputValueHandle_t) -> EVRInputError,
        GetPoseActionDataRelativeToNow: fn(VRActionHandle_t, ETrackingUniverseOrigin, f32, *mut InputPoseActionData_t, u32, VRInputValueHandle_t) -> EVRInputError,
        GetPoseActionDataForNextFrame: fn(VRActionHandle_t, ETrackingUniverseOrigin, *mut InputPoseActionData_t, u32, VRInputValueHandle_t) -> EVRInputError,
        GetSkeletalActionData: fn(VRActionHandle_t, *mut InputSkeletalActionData_t, u32) -> EVRInputError,
        GetDominantHand: fn(*mut ETrackedControllerRole) -> EVRInputError,
        SetDominantHand: fn(ETrackedControllerRole) -> EVRInputError,
        GetEyeTrackingDataRelativeToNow: fn(VRActionHandle_t, ETrackingUniverseOrigin, f32, *mut VREyeTrackingData_t, u32) -> EVRInputError,
        GetEyeTrackingDataForNextFrame: fn(VRActionHandle_t, ETrackingUniverseOrigin, *mut VREyeTrackingData_t, u32) -> EVRInputError,
        GetBoneCount: fn(VRActionHandle_t, *mut u32) -> EVRInputError,
        GetBoneHierarchy: fn(VRActionHandle_t, *mut BoneIndex_t, u32) -> EVRInputError,
        GetBoneName: fn(VRActionHandle_t, BoneIndex_t, *mut c_char, u32) -> EVRInputError,
        GetSkeletalReferenceTransforms: fn(VRActionHandle_t, EVRSkeletalTransformSpace, EVRSkeletalReferencePose, *mut VRBoneTransform_t, u32) -> EVRInputError,
        GetSkeletalTrackingLevel: fn(VRActionHandle_t, *mut EVRSkeletalTrackingLevel) -> EVRInputError,
        GetSkeletalBoneData: fn(VRActionHandle_t, EVRSkeletalTransformSpace, EVRSkeletalMotionRange, *mut VRBoneTransform_t, u32) -> EVRInputError,
        GetSkeletalSummaryData: fn(VRActionHandle_t, EVRSummaryType, *mut VRSkeletalSummaryData_t) -> EVRInputError,
        GetSkeletalBoneDataCompressed: fn(VRActionHandle_t, EVRSkeletalMotionRange, *mut c_void, u32, *mut u32) -> EVRInputError,
        DecompressSkeletalBoneData: fn(*const c_void, u32, EVRSkeletalTransformSpace, *mut VRBoneTransform_t, u32) -> EVRInputError,
        TriggerHapticVibrationAction: fn(VRActionHandle_t, f32, f32, f32, f32, VRInputValueHandle_t) -> EVRInputError,
        GetActionOrigins: fn(VRActionSetHandle_t, VRActionHandle_t, *mut VRInputValueHandle_t, u32) -> EVRInputError,
        GetOriginLocalizedName: fn(VRInputValueHandle_t, *mut c_char, u32, i32) -> EVRInputError,
        GetOriginTrackedDeviceInfo: fn(VRInputValueHandle_t, *mut InputOriginInfo_t, u32) -> EVRInputError,
        GetActionBindingInfo: fn(VRActionHandle_t, *mut InputBindingInfo_t, u32, u32, *mut u32) -> EVRInputError,
        ShowActionOrigins: fn(VRActionSetHandle_t, VRActionHandle_t) -> EVRInputError,
        ShowBindingsForActionSet: fn(*mut VRActiveActionSet_t, u32, u32, VRInputValueHandle_t) -> EVRInputError,
        GetComponentStateForBinding: fn(*const c_char, *const c_char, *const InputBindingInfo_t, u32, u32, *mut RenderModel_ComponentState_t) -> EVRInputError,
        IsUsingLegacyInput: fn() -> bool,
        OpenBindingUI: fn(*const c_char, VRActionSetHandle_t, VRInputValueHandle_t, bool) -> EVRInputError,
        GetBindingVariant: fn(VRInputValueHandle_t, *mut c_char, u32) -> EVRInputError,
    ]
);

static INPUT_CXX_005: CxxObject<InputVTable005> = CxxObject {
    vtable: &InputVTable005::INIT,
};
static INPUT_CXX_006: CxxObject<InputVTable006> = CxxObject {
    vtable: &InputVTable006::INIT,
};
static INPUT_CXX_007: CxxObject<InputVTable007> = CxxObject {
    vtable: &InputVTable007::INIT,
};
static INPUT_CXX_010: CxxObject<InputVTable010> = CxxObject {
    vtable: &InputVTable010::INIT,
};
static INPUT_CXX_011: CxxObject<InputVTable011> = CxxObject {
    vtable: &InputVTable011::INIT,
};

static mut INPUT_FNTBL_005: InputFnTable005 = InputFnTable005::INIT;
static mut INPUT_FNTBL_006: InputFnTable006 = InputFnTable006::INIT;
static mut INPUT_FNTBL_007: InputFnTable007 = InputFnTable007::INIT;
static mut INPUT_FNTBL_010: InputFnTable010 = InputFnTable010::INIT;
static mut INPUT_FNTBL_011: InputFnTable011 = InputFnTable011::INIT;

pub fn get_cxx(version: &str) -> Result<*mut c_void, EVRInitError> {
    let ptr = match version {
        "IVRInput_005" => &INPUT_CXX_005 as *const _ as *mut _,
        "IVRInput_006" => &INPUT_CXX_006 as *const _ as *mut _,
        "IVRInput_007" => &INPUT_CXX_007 as *const _ as *mut _,
        "IVRInput_010" => &INPUT_CXX_010 as *const _ as *mut _,
        "IVRInput_011" => &INPUT_CXX_011 as *const _ as *mut _,
        _ => return Err(VRInitError_Init_InterfaceNotFound),
    };
    Ok(ptr)
}

pub fn get_fn_table(version: &str) -> Result<*mut c_void, EVRInitError> {
    let ptr = match version {
        "IVRInput_005" => std::ptr::addr_of_mut!(INPUT_FNTBL_005).cast(),
        "IVRInput_006" => std::ptr::addr_of_mut!(INPUT_FNTBL_006).cast(),
        "IVRInput_007" => std::ptr::addr_of_mut!(INPUT_FNTBL_007).cast(),
        "IVRInput_010" => std::ptr::addr_of_mut!(INPUT_FNTBL_010).cast(),
        "IVRInput_011" => std::ptr::addr_of_mut!(INPUT_FNTBL_011).cast(),
        _ => return Err(VRInitError_Init_InterfaceNotFound),
    };
    Ok(ptr)
}

#[cfg(test)]
mod tests {
    use std::ffi::CStr;

    use super::impls::*;
    use super::*;
    use crate::actions_json::SKELETON_BONE_COUNT;

    #[test]
    fn skeletal_and_origin_c_abi_methods_work_and_validate_handles() {
        let state = VrClientState::new(0 as EVRApplicationType);
        let manifest = r#"{
            "action_sets": [{"name": "/actions/global", "usage": "leftright"}],
            "actions": [
                {"name": "/actions/global/in/skeletonleft", "type": "skeleton"},
                {"name": "/actions/global/in/trigger", "type": "boolean"}
            ]
        }"#;
        let binding = r#"{
            "bindings": {
                "/actions/global": {
                    "sources": [
                        {
                            "path": "/user/hand/left/input/trigger",
                            "mode": "trigger",
                            "inputs": {
                                "click": {"output": "/actions/global/in/trigger"},
                                "touch": {"output": "/actions/global/in/trigger"}
                            }
                        }
                    ],
                    "skeleton": [
                        {"output": "/actions/global/in/skeletonleft", "path": "/user/hand/left/input/skeleton/left"}
                    ]
                }
            }
        }"#;
        let (skel_h, trig_h) = {
            let mut reg = state.input.lock().unwrap();
            reg.load_manifest_str(manifest, None).unwrap();
            reg.apply_binding_json(binding).unwrap();
            (
                reg.get_action_handle("/actions/global/in/skeletonleft")
                    .unwrap(),
                reg.get_action_handle("/actions/global/in/trigger").unwrap(),
            )
        };

        let mut bone_count = 0_u32;
        assert_eq!(
            GetBoneCount(&state, skel_h, &mut bone_count),
            VRInputError_None
        );
        assert_eq!(bone_count, SKELETON_BONE_COUNT as u32);
        assert_eq!(
            GetBoneCount(&state, trig_h, &mut bone_count),
            VRInputError_WrongType
        );
        assert_eq!(
            GetBoneCount(&state, 0, &mut bone_count),
            VRInputError_InvalidHandle
        );

        let mut parents = [0_i32; SKELETON_BONE_COUNT];
        assert_eq!(
            GetBoneHierarchy(&state, skel_h, parents.as_mut_ptr(), 4),
            VRInputError_BufferTooSmall
        );
        assert_eq!(
            GetBoneHierarchy(
                &state,
                skel_h,
                parents.as_mut_ptr(),
                SKELETON_BONE_COUNT as u32
            ),
            VRInputError_None
        );
        assert_eq!(parents[0], -1);
        assert_eq!(parents[1], 0);
        assert_eq!(parents[26], 0);

        let mut name_buf = [0_i8; 64];
        assert_eq!(
            GetBoneName(
                &state,
                skel_h,
                1,
                name_buf.as_mut_ptr(),
                name_buf.len() as u32
            ),
            VRInputError_None
        );
        // SAFETY: `GetBoneName` NUL-terminates output buffer.
        assert_eq!(
            unsafe { CStr::from_ptr(name_buf.as_ptr()) }
                .to_str()
                .unwrap(),
            "wrist_l"
        );
        assert_eq!(
            GetBoneName(
                &state,
                skel_h,
                99,
                name_buf.as_mut_ptr(),
                name_buf.len() as u32
            ),
            VRInputError_InvalidParam
        );

        let mut skel_data = InputSkeletalActionData_t::default();
        assert_eq!(
            GetSkeletalActionData(
                &state,
                skel_h,
                &mut skel_data,
                std::mem::size_of::<InputSkeletalActionData_t>() as u32
            ),
            VRInputError_None
        );
        assert!(skel_data.activeOrigin != 0);

        let mut summary = VRSkeletalSummaryData_t::default();
        assert_eq!(
            GetSkeletalSummaryData(&state, skel_h, VRSummaryType_FromDevice, &mut summary),
            VRInputError_None
        );

        let mut bones = [VRBoneTransform_t::default(); SKELETON_BONE_COUNT];
        assert_eq!(
            GetSkeletalBoneData(
                &state,
                skel_h,
                VRSkeletalTransformSpace_Model,
                VRSkeletalMotionRange_WithController,
                bones.as_mut_ptr(),
                SKELETON_BONE_COUNT as u32
            ),
            VRInputError_None
        );
        assert_eq!(bones[0].position.v[3], 1.0);
        assert_eq!(
            GetSkeletalReferenceTransforms(
                &state,
                skel_h,
                VRSkeletalTransformSpace_Parent,
                VRSkeletalReferencePose_OpenHand,
                bones.as_mut_ptr(),
                SKELETON_BONE_COUNT as u32
            ),
            VRInputError_None
        );

        // Dual click+touch binding on trigger must deduplicate origins.
        let mut origins = [0_u64; 4];
        assert_eq!(
            GetActionOrigins(&state, 0, trig_h, origins.as_mut_ptr(), 4),
            VRInputError_None
        );
        assert_ne!(origins[0], 0);
        assert_eq!(origins[1], 0);

        let mut info = InputOriginInfo_t {
            devicePath: 0,
            trackedDeviceIndex: 99,
            rchRenderModelComponentName: [0; 128],
        };
        assert_eq!(
            GetOriginTrackedDeviceInfo(
                &state,
                origins[0],
                &mut info,
                std::mem::size_of::<InputOriginInfo_t>() as u32
            ),
            VRInputError_None
        );
        assert_eq!(info.trackedDeviceIndex, 1);
        assert_ne!(info.devicePath, origins[0]);
        assert_eq!(
            GetOriginTrackedDeviceInfo(
                &state,
                0,
                &mut info,
                std::mem::size_of::<InputOriginInfo_t>() as u32
            ),
            VRInputError_InvalidHandle
        );

        let mut binding_infos = [InputBindingInfo_t {
            rchDevicePathName: [0; 128],
            rchInputPathName: [0; 128],
            rchModeName: [0; 128],
            rchSlotName: [0; 128],
            rchInputSourceType: [0; 32],
        }; 4];
        let mut returned = 0_u32;
        assert_eq!(
            GetActionBindingInfo(
                &state,
                trig_h,
                binding_infos.as_mut_ptr(),
                std::mem::size_of::<InputBindingInfo_t>() as u32,
                binding_infos.len() as u32,
                &mut returned
            ),
            VRInputError_None
        );
        assert_eq!(returned, 2);
        // SAFETY: `GetActionBindingInfo` writes NUL-terminated UTF-8 strings.
        unsafe {
            assert_eq!(
                CStr::from_ptr(binding_infos[0].rchDevicePathName.as_ptr())
                    .to_str()
                    .unwrap(),
                "/user/hand/left"
            );
            assert_eq!(
                CStr::from_ptr(binding_infos[0].rchInputPathName.as_ptr())
                    .to_str()
                    .unwrap(),
                "/input/trigger"
            );
            assert_eq!(
                CStr::from_ptr(binding_infos[0].rchModeName.as_ptr())
                    .to_str()
                    .unwrap(),
                "trigger"
            );
            assert_eq!(
                CStr::from_ptr(binding_infos[0].rchInputSourceType.as_ptr())
                    .to_str()
                    .unwrap(),
                "trigger"
            );
        }

        // Grip origin maps to `button_grip` to match the Touch Plus render model component.
        let mut grip_origin = 0_u64;
        assert_eq!(
            GetInputSourceHandle(&state, c"/user/hand/left/input/grip".as_ptr(), &mut grip_origin),
            VRInputError_None
        );
        let mut grip_info = InputOriginInfo_t {
            devicePath: 0,
            trackedDeviceIndex: 99,
            rchRenderModelComponentName: [0; 128],
        };
        assert_eq!(
            GetOriginTrackedDeviceInfo(
                &state,
                grip_origin,
                &mut grip_info,
                std::mem::size_of::<InputOriginInfo_t>() as u32
            ),
            VRInputError_None
        );
        // SAFETY: `GetOriginTrackedDeviceInfo` writes a NUL-terminated component name.
        let grip_comp = unsafe {
            CStr::from_ptr(grip_info.rchRenderModelComponentName.as_ptr())
                .to_str()
                .unwrap()
        };
        assert_eq!(grip_comp, "button_grip");

        // GetComponentStateForBinding rejects null output and serves animated component state.
        assert_eq!(
            GetComponentStateForBinding(
                &state,
                c"oculus_quest2_controller_left".as_ptr(),
                c"trigger".as_ptr(),
                binding_infos.as_ptr(),
                std::mem::size_of::<InputBindingInfo_t>() as u32,
                1,
                std::ptr::null_mut(),
            ),
            VRInputError_InvalidParam
        );
        let mut comp_state = RenderModel_ComponentState_t::default();
        assert_eq!(
            GetComponentStateForBinding(
                &state,
                c"oculus_quest2_controller_left".as_ptr(),
                c"trigger".as_ptr(),
                binding_infos.as_ptr(),
                std::mem::size_of::<InputBindingInfo_t>() as u32,
                1,
                &mut comp_state,
            ),
            VRInputError_None
        );
        assert_ne!(comp_state.uProperties & VRComponentProperty_IsVisible, 0);
        assert_eq!(comp_state.uProperties & VRComponentProperty_IsStatic, 0);
    }
}
