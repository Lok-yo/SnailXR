//! `IVRCompositor` C++ vtables (`022`/`024`/`026`/`027`/`028`/`029`) and `FnTable:` exports.

#![allow(non_snake_case, non_camel_case_types)]

use std::ffi::{c_char, c_void};
use std::sync::atomic::Ordering;

use crate::abi::*;
use crate::interfaces::{write_c_str_out, CxxObject};
use crate::state::VrClientState;
use crate::vk_export::{required_device_extensions, REQUIRED_INSTANCE_EXTENSIONS};
use crate::{def_dual_vtables, vr_methods};

vr_methods! {
    fn SetTrackingSpace(state: &VrClientState, eOrigin: ETrackingUniverseOrigin) -> () {
        let clamped = match eOrigin {
            TrackingUniverseSeated => TrackingUniverseSeated,
            TrackingUniverseRawAndUncalibrated => TrackingUniverseRawAndUncalibrated,
            _ => TrackingUniverseStanding,
        };
        state.tracking_origin.store(clamped as u32, Ordering::Release);
    }

    fn GetTrackingSpace(state: &VrClientState) -> ETrackingUniverseOrigin {
        state.tracking_origin.load(Ordering::Acquire) as ETrackingUniverseOrigin
    }

    fn WaitGetPoses(
        state: &VrClientState,
        pRenderPoseArray: *mut TrackedDevicePose_t,
        unRenderPoseArrayCount: u32,
        pGamePoseArray: *mut TrackedDevicePose_t,
        unGamePoseArrayCount: u32
    ) -> EVRCompositorError {
        let render = if !pRenderPoseArray.is_null() && unRenderPoseArrayCount > 0 {
            // SAFETY: caller provides `unRenderPoseArrayCount` writable elements.
            unsafe { std::slice::from_raw_parts_mut(pRenderPoseArray, unRenderPoseArrayCount as usize) }
        } else {
            &mut []
        };
        let game = if !pGamePoseArray.is_null() && unGamePoseArrayCount > 0 {
            // SAFETY: caller provides `unGamePoseArrayCount` writable elements.
            unsafe { std::slice::from_raw_parts_mut(pGamePoseArray, unGamePoseArrayCount as usize) }
        } else {
            &mut []
        };
        state.wait_get_poses(render, game)
    }

    fn GetLastPoses(
        state: &VrClientState,
        pRenderPoseArray: *mut TrackedDevicePose_t,
        unRenderPoseArrayCount: u32,
        pGamePoseArray: *mut TrackedDevicePose_t,
        unGamePoseArrayCount: u32
    ) -> EVRCompositorError {
        let render = if !pRenderPoseArray.is_null() && unRenderPoseArrayCount > 0 {
            // SAFETY: caller provides `unRenderPoseArrayCount` writable elements.
            unsafe { std::slice::from_raw_parts_mut(pRenderPoseArray, unRenderPoseArrayCount as usize) }
        } else {
            &mut []
        };
        let game = if !pGamePoseArray.is_null() && unGamePoseArrayCount > 0 {
            // SAFETY: caller provides `unGamePoseArrayCount` writable elements.
            unsafe { std::slice::from_raw_parts_mut(pGamePoseArray, unGamePoseArrayCount as usize) }
        } else {
            &mut []
        };
        state.last_poses(render, game)
    }

    fn GetLastPoseForTrackedDeviceIndex(
        state: &VrClientState,
        unDeviceIndex: TrackedDeviceIndex_t,
        pOutputPose: *mut TrackedDevicePose_t,
        pOutputGamePose: *mut TrackedDevicePose_t
    ) -> EVRCompositorError {
        match state.last_pose_for_index(unDeviceIndex) {
            Ok((render_pose, game_pose)) => {
                if !pOutputPose.is_null() {
                    // SAFETY: caller provides writable `TrackedDevicePose_t`.
                    unsafe { *pOutputPose = render_pose };
                }
                if !pOutputGamePose.is_null() {
                    // SAFETY: caller provides writable `TrackedDevicePose_t`.
                    unsafe { *pOutputGamePose = game_pose };
                }
                VRCompositorError_None
            }
            Err(e) => e,
        }
    }

    fn GetSubmitTexture(
        _state: &VrClientState,
        _pOutTexture: *mut Texture_t,
        pNeedsFlush: *mut bool,
        _eUsage: i32,
        _pTexture: *const Texture_t,
        _pBounds: *const VRTextureBounds_t,
        _nSubmitFlags: EVRSubmitFlags
    ) -> EVRCompositorError {
        if !pNeedsFlush.is_null() {
            // SAFETY: writable bool pointer when provided.
            unsafe { *pNeedsFlush = false };
        }
        VRCompositorError_RequestFailed
    }

    fn Submit(
        state: &VrClientState,
        eEye: EVREye,
        pTexture: *const Texture_t,
        pBounds: *const VRTextureBounds_t,
        nSubmitFlags: EVRSubmitFlags
    ) -> EVRCompositorError {
        submit_texture_common(state, eEye, pTexture, None, pBounds, nSubmitFlags)
    }

    fn SubmitWithArrayIndex(
        state: &VrClientState,
        eEye: EVREye,
        pTexture: *const Texture_t,
        unTextureArrayIndex: u32,
        pBounds: *const VRTextureBounds_t,
        nSubmitFlags: EVRSubmitFlags
    ) -> EVRCompositorError {
        submit_texture_common(
            state,
            eEye,
            pTexture,
            Some(unTextureArrayIndex),
            pBounds,
            nSubmitFlags,
        )
    }

    fn ClearLastSubmittedFrame(state: &VrClientState) -> () {
        state.clear_last_submitted_frame();
    }

    fn PostPresentHandoff(_state: &VrClientState) -> () {}

    fn GetFrameTiming(
        state: &VrClientState,
        pTiming: *mut Compositor_FrameTiming,
        unFramesAgo: u32
    ) -> bool {
        if pTiming.is_null() {
            return false;
        }
        // SAFETY: `pTiming` is non-null caller pointer to `Compositor_FrameTiming`.
        let n_size = unsafe { std::ptr::addr_of!((*pTiming).m_nSize).read_unaligned() };
        let expected = std::mem::size_of::<Compositor_FrameTiming>() as u32;
        if n_size != 0 && n_size < expected {
            return false;
        }
        let timing = build_frame_timing(state, unFramesAgo);
        // SAFETY: caller ensured `pTiming` fits `Compositor_FrameTiming`.
        unsafe { std::ptr::write_unaligned(pTiming, timing) };
        true
    }

    fn GetFrameTimings(
        state: &VrClientState,
        pTiming: *mut Compositor_FrameTiming,
        nFrames: u32
    ) -> u32 {
        if pTiming.is_null() || nFrames == 0 {
            return 0;
        }
        // SAFETY: caller supplies array of `nFrames` timings with entry 0 initialized.
        let n_size = unsafe { std::ptr::addr_of!((*pTiming).m_nSize).read_unaligned() };
        let expected = std::mem::size_of::<Compositor_FrameTiming>() as u32;
        if n_size != 0 && n_size < expected {
            return 0;
        }
        let count = nFrames.min(8);
        for i in 0..count {
            let ago = count - 1 - i;
            let timing = build_frame_timing(state, ago);
            // SAFETY: offset `i < nFrames`.
            unsafe { std::ptr::write_unaligned(pTiming.add(i as usize), timing) };
        }
        count
    }

    fn GetFrameTimeRemaining(state: &VrClientState) -> f32 {
        let hz = state.feedback.refresh_hz().max(30.0);
        (1.0 / hz) * 0.5
    }

    fn GetCumulativeStats(
        state: &VrClientState,
        pStats: *mut Compositor_CumulativeStats,
        nStatsSizeInBytes: u32
    ) -> () {
        if pStats.is_null() || nStatsSizeInBytes < std::mem::size_of::<Compositor_CumulativeStats>() as u32 {
            return;
        }
        let frames = state.frame_index.load(Ordering::Acquire) as u32;
        let dropped = state.feedback.dropped_late_frames.load(Ordering::Acquire) as u32;
        let out = Compositor_CumulativeStats {
            m_nPid: std::process::id(),
            m_nNumFramePresents: frames,
            m_nNumDroppedFrames: dropped,
            ..Compositor_CumulativeStats::default()
        };
        // SAFETY: caller verified `nStatsSizeInBytes >= size_of::<Compositor_CumulativeStats>()`.
        unsafe { *pStats = out };
    }

    fn FadeToColor(
        state: &VrClientState,
        fSeconds: f32,
        fRed: f32,
        fGreen: f32,
        fBlue: f32,
        fAlpha: f32,
        bBackground: bool
    ) -> () {
        state.fade_to_color(fSeconds, fRed, fGreen, fBlue, fAlpha, bBackground);
    }

    fn GetCurrentFadeColor(state: &VrClientState, bBackground: bool) -> HmdColor_t {
        state.current_fade_color(bBackground)
    }

    fn FadeGrid(state: &VrClientState, fSeconds: f32, bFadeGridIn: bool) -> () {
        state.fade_grid(fSeconds, bFadeGridIn);
    }

    fn GetCurrentGridAlpha(state: &VrClientState) -> f32 {
        state.current_grid_alpha()
    }

    fn SetSkyboxOverride(
        state: &VrClientState,
        pTextures: *const Texture_t,
        unTextureCount: u32
    ) -> EVRCompositorError {
        if pTextures.is_null() || !matches!(unTextureCount, 1 | 2 | 6) {
            return VRCompositorError_InvalidTexture;
        }
        // SAFETY: caller provides `unTextureCount` readable `Texture_t` entries.
        let textures = unsafe { std::slice::from_raw_parts(pTextures, unTextureCount as usize) };
        state.set_skybox_override(textures)
    }

    fn ClearSkyboxOverride(state: &VrClientState) -> () {
        state.clear_skybox_override();
    }
    fn CompositorBringToFront(_state: &VrClientState) -> () {}
    fn CompositorGoToBack(_state: &VrClientState) -> () {}
    fn CompositorQuit(_state: &VrClientState) -> () {}

    fn IsFullscreen(_state: &VrClientState) -> bool {
        true
    }

    fn GetCurrentSceneFocusProcess(_state: &VrClientState) -> u32 {
        std::process::id()
    }

    fn GetLastFrameRenderer(_state: &VrClientState) -> u32 {
        std::process::id()
    }

    fn CanRenderScene(state: &VrClientState) -> bool {
        state.initialized.load(Ordering::Acquire)
    }

    fn ShowMirrorWindow(_state: &VrClientState) -> () {}
    fn HideMirrorWindow(_state: &VrClientState) -> () {}

    fn IsMirrorWindowVisible(_state: &VrClientState) -> bool {
        false
    }

    fn CompositorDumpImages(_state: &VrClientState) -> () {}

    fn ShouldAppRenderWithLowResources(_state: &VrClientState) -> bool {
        false
    }

    fn ForceInterleavedReprojectionOn(_state: &VrClientState, _bOverride: bool) -> () {}
    fn ForceReconnectProcess(_state: &VrClientState) -> () {}
    fn SuspendRendering(state: &VrClientState, bSuspend: bool) -> () {
        state.suspend_rendering(bSuspend);
    }

    fn GetMirrorTextureD3D11(
        _state: &VrClientState,
        _eEye: EVREye,
        _pD3D11DeviceOrResource: *mut c_void,
        _ppD3D11ShaderResourceView: *mut *mut c_void
    ) -> EVRCompositorError {
        VRCompositorError_RequestFailed
    }

    fn ReleaseMirrorTextureD3D11(_state: &VrClientState, _pD3D11ShaderResourceView: *mut c_void) -> () {}

    fn GetMirrorTextureGL(
        _state: &VrClientState,
        _eEye: EVREye,
        _pglTextureId: *mut u32,
        _pglSharedTextureHandle: *mut *mut c_void
    ) -> EVRCompositorError {
        VRCompositorError_RequestFailed
    }

    fn ReleaseSharedGLTexture(
        _state: &VrClientState,
        _glTextureId: u32,
        _glSharedTextureHandle: *mut c_void
    ) -> bool {
        false
    }

    fn LockGLSharedTextureForAccess(_state: &VrClientState, _glSharedTextureHandle: *mut c_void) -> () {}
    fn UnlockGLSharedTextureForAccess(_state: &VrClientState, _glSharedTextureHandle: *mut c_void) -> () {}

    fn GetVulkanInstanceExtensionsRequired(
        _state: &VrClientState,
        pchValue: *mut c_char,
        unBufferSize: u32
    ) -> u32 {
        if REQUIRED_INSTANCE_EXTENSIONS.is_empty() {
            if !pchValue.is_null() && unBufferSize > 0 {
                // SAFETY: caller supplies writable buffer of `unBufferSize`.
                unsafe { *pchValue = 0 };
            }
            0
        } else {
            write_c_str_out(pchValue, unBufferSize, REQUIRED_INSTANCE_EXTENSIONS)
        }
    }

    fn GetVulkanDeviceExtensionsRequired(
        _state: &VrClientState,
        _pPhysicalDevice: *mut c_void,
        pchValue: *mut c_char,
        unBufferSize: u32
    ) -> u32 {
        write_c_str_out(pchValue, unBufferSize, required_device_extensions())
    }

    fn SetExplicitTimingMode(state: &VrClientState, eTimingMode: EVRCompositorTimingMode) -> () {
        state.timing_mode.store(eTimingMode as u32, Ordering::Release);
    }

    fn SubmitExplicitTimingData(_state: &VrClientState) -> EVRCompositorError {
        VRCompositorError_None
    }

    fn IsMotionSmoothingEnabled(_state: &VrClientState) -> bool {
        false
    }

    fn IsMotionSmoothingSupported(_state: &VrClientState) -> bool {
        false
    }

    fn IsCurrentSceneFocusAppLoading(state: &VrClientState) -> bool {
        state.is_rendering_suspended()
    }

    fn SetStageOverride_Async(
        _state: &VrClientState,
        _pchRenderModelPath: *const c_char,
        _pTransform: *const HmdMatrix34_t,
        _pRenderSettings: *const c_void,
        _nSizeOfRenderSettings: u32
    ) -> EVRCompositorError {
        VRCompositorError_None
    }

    fn ClearStageOverride(_state: &VrClientState) -> () {}

    fn GetCompositorBenchmarkResults(
        _state: &VrClientState,
        pBenchmarkResults: *mut Compositor_BenchmarkResults,
        nSizeOfBenchmarkResults: u32
    ) -> bool {
        if pBenchmarkResults.is_null()
            || nSizeOfBenchmarkResults < std::mem::size_of::<Compositor_BenchmarkResults>() as u32
        {
            return false;
        }
        // SAFETY: caller guarantees valid pointer of size `Compositor_BenchmarkResults`.
        unsafe {
            *pBenchmarkResults = Compositor_BenchmarkResults {
                m_flMegaPixelsPerSecond: 1000.0,
                m_flHmdRecommendedMegaPixelsPerSecond: 800.0,
            };
        }
        true
    }

    fn GetLastPosePredictionIDs(
        state: &VrClientState,
        pRenderPosePredictionID: *mut u32,
        pGamePosePredictionID: *mut u32
    ) -> EVRCompositorError {
        let cur = state.frame_index.load(Ordering::Acquire) as u32;
        if !pRenderPosePredictionID.is_null() {
            // SAFETY: caller provides writable `u32`.
            unsafe { *pRenderPosePredictionID = cur };
        }
        if !pGamePosePredictionID.is_null() {
            // SAFETY: caller provides writable `u32`.
            unsafe { *pGamePosePredictionID = cur.saturating_add(1) };
        }
        VRCompositorError_None
    }

    fn GetPosesForFrame(
        state: &VrClientState,
        _unPosePredictionID: u32,
        pPoseArray: *mut TrackedDevicePose_t,
        unPoseArrayCount: u32
    ) -> EVRCompositorError {
        let slice = if !pPoseArray.is_null() && unPoseArrayCount > 0 {
            // SAFETY: caller provides `unPoseArrayCount` writable elements.
            unsafe { std::slice::from_raw_parts_mut(pPoseArray, unPoseArrayCount as usize) }
        } else {
            &mut []
        };
        state.last_poses(slice, &mut [])
    }
}

fn submit_texture_common(
    state: &VrClientState,
    eEye: EVREye,
    pTexture: *const Texture_t,
    explicit_array_index: Option<u32>,
    pBounds: *const VRTextureBounds_t,
    nSubmitFlags: EVRSubmitFlags,
) -> EVRCompositorError {
    if pTexture.is_null() {
        return VRCompositorError_InvalidTexture;
    }
    // SAFETY: `pTexture` checked non-null; OpenVR app guarantees valid `Texture_t`.
    let tex = unsafe { &*pTexture };
    if tex.eType != TextureType_Vulkan {
        if std::env::var_os("SNAILXR_LOG").is_some_and(|v| v != "0") {
            eprintln!(
                "[snail-vrclient] unsupported Submit texture eType={}",
                tex.eType
            );
        }
        return VRCompositorError_TextureUsesUnsupportedFormat;
    }
    if tex.handle.is_null() {
        return VRCompositorError_InvalidTexture;
    }
    // SAFETY: `pBounds` is optional (`NULL` means full [0..1] quad).
    let bounds = unsafe { pBounds.as_ref() };
    if (nSubmitFlags & Submit_VulkanTextureWithArrayData) != 0 {
        // SAFETY: `Submit_VulkanTextureWithArrayData` flag certifies handle points to `VRVulkanTextureArrayData_t`.
        let arr = unsafe { &*(tex.handle.cast::<VRVulkanTextureArrayData_t>()) };
        let layer = explicit_array_index.unwrap_or(arr.m_unArrayIndex);
        state.submit_vulkan_eye(eEye, &arr.base, layer, bounds)
    } else {
        // SAFETY: Vulkan texture handle points to `VRVulkanTextureData_t`.
        let vk_tex = unsafe { &*(tex.handle.cast::<VRVulkanTextureData_t>()) };
        state.submit_vulkan_eye(eEye, vk_tex, explicit_array_index.unwrap_or(0), bounds)
    }
}

fn build_frame_timing(state: &VrClientState, frames_ago: u32) -> Compositor_FrameTiming {
    let cur = state.frame_index.load(Ordering::Acquire);
    let idx = cur.saturating_sub(u64::from(frames_ago)) as u32;
    let hz = state.feedback.refresh_hz().max(30.0);
    let period_ms = 1000.0 / hz;
    let submit_ns = state.feedback.last_render_work_ns.load(Ordering::Acquire);
    let submit_ms = if submit_ns > 0 {
        (submit_ns as f64 / 1_000_000.0) as f32
    } else {
        1.0
    };
    let elapsed_s = state.started_at.elapsed().as_secs_f64();
    let (poses, _, _) = state.snapshot_poses(state.tracking_origin.load(Ordering::Acquire) as i32);
    Compositor_FrameTiming {
        m_nSize: std::mem::size_of::<Compositor_FrameTiming>() as u32,
        m_nFrameIndex: idx,
        m_nNumFramePresents: 1,
        m_nNumMisPresented: 0,
        m_nNumDroppedFrames: state.feedback.dropped_late_frames.load(Ordering::Acquire) as u32,
        m_nReprojectionFlags: 0,
        m_flSystemTimeInSeconds: elapsed_s - f64::from(frames_ago) * (f64::from(period_ms) * 0.001),
        m_flClientFrameIntervalMs: period_ms,
        m_flSubmitFrameMs: submit_ms,
        m_flTransferLatencyMs: 2.0,
        m_HmdPose: poses[0],
        ..Compositor_FrameTiming::default()
    }
}

// IVRCompositor_022 (v1.0.17: 43 methods, 0..42)
def_dual_vtables!(
    CompositorVTable022,
    CompositorFnTable022,
    [
        SetTrackingSpace: fn(ETrackingUniverseOrigin) -> (),
        GetTrackingSpace: fn() -> ETrackingUniverseOrigin,
        WaitGetPoses: fn(*mut TrackedDevicePose_t, u32, *mut TrackedDevicePose_t, u32) -> EVRCompositorError,
        GetLastPoses: fn(*mut TrackedDevicePose_t, u32, *mut TrackedDevicePose_t, u32) -> EVRCompositorError,
        GetLastPoseForTrackedDeviceIndex: fn(TrackedDeviceIndex_t, *mut TrackedDevicePose_t, *mut TrackedDevicePose_t) -> EVRCompositorError,
        Submit: fn(EVREye, *const Texture_t, *const VRTextureBounds_t, EVRSubmitFlags) -> EVRCompositorError,
        ClearLastSubmittedFrame: fn() -> (),
        PostPresentHandoff: fn() -> (),
        GetFrameTiming: fn(*mut Compositor_FrameTiming, u32) -> bool,
        GetFrameTimings: fn(*mut Compositor_FrameTiming, u32) -> u32,
        GetFrameTimeRemaining: fn() -> f32,
        GetCumulativeStats: fn(*mut Compositor_CumulativeStats, u32) -> (),
        FadeToColor: fn(f32, f32, f32, f32, f32, bool) -> (),
        GetCurrentFadeColor: fn(bool) -> HmdColor_t,
        FadeGrid: fn(f32, bool) -> (),
        GetCurrentGridAlpha: fn() -> f32,
        SetSkyboxOverride: fn(*const Texture_t, u32) -> EVRCompositorError,
        ClearSkyboxOverride: fn() -> (),
        CompositorBringToFront: fn() -> (),
        CompositorGoToBack: fn() -> (),
        CompositorQuit: fn() -> (),
        IsFullscreen: fn() -> bool,
        GetCurrentSceneFocusProcess: fn() -> u32,
        GetLastFrameRenderer: fn() -> u32,
        CanRenderScene: fn() -> bool,
        ShowMirrorWindow: fn() -> (),
        HideMirrorWindow: fn() -> (),
        IsMirrorWindowVisible: fn() -> bool,
        CompositorDumpImages: fn() -> (),
        ShouldAppRenderWithLowResources: fn() -> bool,
        ForceInterleavedReprojectionOn: fn(bool) -> (),
        ForceReconnectProcess: fn() -> (),
        SuspendRendering: fn(bool) -> (),
        GetMirrorTextureD3D11: fn(EVREye, *mut c_void, *mut *mut c_void) -> EVRCompositorError,
        ReleaseMirrorTextureD3D11: fn(*mut c_void) -> (),
        GetMirrorTextureGL: fn(EVREye, *mut u32, *mut *mut c_void) -> EVRCompositorError,
        ReleaseSharedGLTexture: fn(u32, *mut c_void) -> bool,
        LockGLSharedTextureForAccess: fn(*mut c_void) -> (),
        UnlockGLSharedTextureForAccess: fn(*mut c_void) -> (),
        GetVulkanInstanceExtensionsRequired: fn(*mut c_char, u32) -> u32,
        GetVulkanDeviceExtensionsRequired: fn(*mut c_void, *mut c_char, u32) -> u32,
        SetExplicitTimingMode: fn(EVRCompositorTimingMode) -> (),
        SubmitExplicitTimingData: fn() -> EVRCompositorError,
    ]
);

// IVRCompositor_024 / 026 / 027 (v1.10..v1.23: 51 methods, 0..50)
def_dual_vtables!(
    CompositorVTable027,
    CompositorFnTable027,
    [
        SetTrackingSpace: fn(ETrackingUniverseOrigin) -> (),
        GetTrackingSpace: fn() -> ETrackingUniverseOrigin,
        WaitGetPoses: fn(*mut TrackedDevicePose_t, u32, *mut TrackedDevicePose_t, u32) -> EVRCompositorError,
        GetLastPoses: fn(*mut TrackedDevicePose_t, u32, *mut TrackedDevicePose_t, u32) -> EVRCompositorError,
        GetLastPoseForTrackedDeviceIndex: fn(TrackedDeviceIndex_t, *mut TrackedDevicePose_t, *mut TrackedDevicePose_t) -> EVRCompositorError,
        Submit: fn(EVREye, *const Texture_t, *const VRTextureBounds_t, EVRSubmitFlags) -> EVRCompositorError,
        ClearLastSubmittedFrame: fn() -> (),
        PostPresentHandoff: fn() -> (),
        GetFrameTiming: fn(*mut Compositor_FrameTiming, u32) -> bool,
        GetFrameTimings: fn(*mut Compositor_FrameTiming, u32) -> u32,
        GetFrameTimeRemaining: fn() -> f32,
        GetCumulativeStats: fn(*mut Compositor_CumulativeStats, u32) -> (),
        FadeToColor: fn(f32, f32, f32, f32, f32, bool) -> (),
        GetCurrentFadeColor: fn(bool) -> HmdColor_t,
        FadeGrid: fn(f32, bool) -> (),
        GetCurrentGridAlpha: fn() -> f32,
        SetSkyboxOverride: fn(*const Texture_t, u32) -> EVRCompositorError,
        ClearSkyboxOverride: fn() -> (),
        CompositorBringToFront: fn() -> (),
        CompositorGoToBack: fn() -> (),
        CompositorQuit: fn() -> (),
        IsFullscreen: fn() -> bool,
        GetCurrentSceneFocusProcess: fn() -> u32,
        GetLastFrameRenderer: fn() -> u32,
        CanRenderScene: fn() -> bool,
        ShowMirrorWindow: fn() -> (),
        HideMirrorWindow: fn() -> (),
        IsMirrorWindowVisible: fn() -> bool,
        CompositorDumpImages: fn() -> (),
        ShouldAppRenderWithLowResources: fn() -> bool,
        ForceInterleavedReprojectionOn: fn(bool) -> (),
        ForceReconnectProcess: fn() -> (),
        SuspendRendering: fn(bool) -> (),
        GetMirrorTextureD3D11: fn(EVREye, *mut c_void, *mut *mut c_void) -> EVRCompositorError,
        ReleaseMirrorTextureD3D11: fn(*mut c_void) -> (),
        GetMirrorTextureGL: fn(EVREye, *mut u32, *mut *mut c_void) -> EVRCompositorError,
        ReleaseSharedGLTexture: fn(u32, *mut c_void) -> bool,
        LockGLSharedTextureForAccess: fn(*mut c_void) -> (),
        UnlockGLSharedTextureForAccess: fn(*mut c_void) -> (),
        GetVulkanInstanceExtensionsRequired: fn(*mut c_char, u32) -> u32,
        GetVulkanDeviceExtensionsRequired: fn(*mut c_void, *mut c_char, u32) -> u32,
        SetExplicitTimingMode: fn(EVRCompositorTimingMode) -> (),
        SubmitExplicitTimingData: fn() -> EVRCompositorError,
        IsMotionSmoothingEnabled: fn() -> bool,
        IsMotionSmoothingSupported: fn() -> bool,
        IsCurrentSceneFocusAppLoading: fn() -> bool,
        SetStageOverride_Async: fn(*const c_char, *const HmdMatrix34_t, *const c_void, u32) -> EVRCompositorError,
        ClearStageOverride: fn() -> (),
        GetCompositorBenchmarkResults: fn(*mut Compositor_BenchmarkResults, u32) -> bool,
        GetLastPosePredictionIDs: fn(*mut u32, *mut u32) -> EVRCompositorError,
        GetPosesForFrame: fn(u32, *mut TrackedDevicePose_t, u32) -> EVRCompositorError,
    ]
);

// IVRCompositor_028 (v2.5.1: 52 methods, SubmitWithArrayIndex at slot 6)
def_dual_vtables!(
    CompositorVTable028,
    CompositorFnTable028,
    [
        SetTrackingSpace: fn(ETrackingUniverseOrigin) -> (),
        GetTrackingSpace: fn() -> ETrackingUniverseOrigin,
        WaitGetPoses: fn(*mut TrackedDevicePose_t, u32, *mut TrackedDevicePose_t, u32) -> EVRCompositorError,
        GetLastPoses: fn(*mut TrackedDevicePose_t, u32, *mut TrackedDevicePose_t, u32) -> EVRCompositorError,
        GetLastPoseForTrackedDeviceIndex: fn(TrackedDeviceIndex_t, *mut TrackedDevicePose_t, *mut TrackedDevicePose_t) -> EVRCompositorError,
        Submit: fn(EVREye, *const Texture_t, *const VRTextureBounds_t, EVRSubmitFlags) -> EVRCompositorError,
        SubmitWithArrayIndex: fn(EVREye, *const Texture_t, u32, *const VRTextureBounds_t, EVRSubmitFlags) -> EVRCompositorError,
        ClearLastSubmittedFrame: fn() -> (),
        PostPresentHandoff: fn() -> (),
        GetFrameTiming: fn(*mut Compositor_FrameTiming, u32) -> bool,
        GetFrameTimings: fn(*mut Compositor_FrameTiming, u32) -> u32,
        GetFrameTimeRemaining: fn() -> f32,
        GetCumulativeStats: fn(*mut Compositor_CumulativeStats, u32) -> (),
        FadeToColor: fn(f32, f32, f32, f32, f32, bool) -> (),
        GetCurrentFadeColor: fn(bool) -> HmdColor_t,
        FadeGrid: fn(f32, bool) -> (),
        GetCurrentGridAlpha: fn() -> f32,
        SetSkyboxOverride: fn(*const Texture_t, u32) -> EVRCompositorError,
        ClearSkyboxOverride: fn() -> (),
        CompositorBringToFront: fn() -> (),
        CompositorGoToBack: fn() -> (),
        CompositorQuit: fn() -> (),
        IsFullscreen: fn() -> bool,
        GetCurrentSceneFocusProcess: fn() -> u32,
        GetLastFrameRenderer: fn() -> u32,
        CanRenderScene: fn() -> bool,
        ShowMirrorWindow: fn() -> (),
        HideMirrorWindow: fn() -> (),
        IsMirrorWindowVisible: fn() -> bool,
        CompositorDumpImages: fn() -> (),
        ShouldAppRenderWithLowResources: fn() -> bool,
        ForceInterleavedReprojectionOn: fn(bool) -> (),
        ForceReconnectProcess: fn() -> (),
        SuspendRendering: fn(bool) -> (),
        GetMirrorTextureD3D11: fn(EVREye, *mut c_void, *mut *mut c_void) -> EVRCompositorError,
        ReleaseMirrorTextureD3D11: fn(*mut c_void) -> (),
        GetMirrorTextureGL: fn(EVREye, *mut u32, *mut *mut c_void) -> EVRCompositorError,
        ReleaseSharedGLTexture: fn(u32, *mut c_void) -> bool,
        LockGLSharedTextureForAccess: fn(*mut c_void) -> (),
        UnlockGLSharedTextureForAccess: fn(*mut c_void) -> (),
        GetVulkanInstanceExtensionsRequired: fn(*mut c_char, u32) -> u32,
        GetVulkanDeviceExtensionsRequired: fn(*mut c_void, *mut c_char, u32) -> u32,
        SetExplicitTimingMode: fn(EVRCompositorTimingMode) -> (),
        SubmitExplicitTimingData: fn() -> EVRCompositorError,
        IsMotionSmoothingEnabled: fn() -> bool,
        IsMotionSmoothingSupported: fn() -> bool,
        IsCurrentSceneFocusAppLoading: fn() -> bool,
        SetStageOverride_Async: fn(*const c_char, *const HmdMatrix34_t, *const c_void, u32) -> EVRCompositorError,
        ClearStageOverride: fn() -> (),
        GetCompositorBenchmarkResults: fn(*mut Compositor_BenchmarkResults, u32) -> bool,
        GetLastPosePredictionIDs: fn(*mut u32, *mut u32) -> EVRCompositorError,
        GetPosesForFrame: fn(u32, *mut TrackedDevicePose_t, u32) -> EVRCompositorError,
    ]
);

// IVRCompositor_029 (v2.15.6: 53 methods, GetSubmitTexture at slot 5, Submit at 6, SubmitWithArrayIndex at 7)
def_dual_vtables!(
    CompositorVTable029,
    CompositorFnTable029,
    [
        SetTrackingSpace: fn(ETrackingUniverseOrigin) -> (),
        GetTrackingSpace: fn() -> ETrackingUniverseOrigin,
        WaitGetPoses: fn(*mut TrackedDevicePose_t, u32, *mut TrackedDevicePose_t, u32) -> EVRCompositorError,
        GetLastPoses: fn(*mut TrackedDevicePose_t, u32, *mut TrackedDevicePose_t, u32) -> EVRCompositorError,
        GetLastPoseForTrackedDeviceIndex: fn(TrackedDeviceIndex_t, *mut TrackedDevicePose_t, *mut TrackedDevicePose_t) -> EVRCompositorError,
        GetSubmitTexture: fn(*mut Texture_t, *mut bool, i32, *const Texture_t, *const VRTextureBounds_t, EVRSubmitFlags) -> EVRCompositorError,
        Submit: fn(EVREye, *const Texture_t, *const VRTextureBounds_t, EVRSubmitFlags) -> EVRCompositorError,
        SubmitWithArrayIndex: fn(EVREye, *const Texture_t, u32, *const VRTextureBounds_t, EVRSubmitFlags) -> EVRCompositorError,
        ClearLastSubmittedFrame: fn() -> (),
        PostPresentHandoff: fn() -> (),
        GetFrameTiming: fn(*mut Compositor_FrameTiming, u32) -> bool,
        GetFrameTimings: fn(*mut Compositor_FrameTiming, u32) -> u32,
        GetFrameTimeRemaining: fn() -> f32,
        GetCumulativeStats: fn(*mut Compositor_CumulativeStats, u32) -> (),
        FadeToColor: fn(f32, f32, f32, f32, f32, bool) -> (),
        GetCurrentFadeColor: fn(bool) -> HmdColor_t,
        FadeGrid: fn(f32, bool) -> (),
        GetCurrentGridAlpha: fn() -> f32,
        SetSkyboxOverride: fn(*const Texture_t, u32) -> EVRCompositorError,
        ClearSkyboxOverride: fn() -> (),
        CompositorBringToFront: fn() -> (),
        CompositorGoToBack: fn() -> (),
        CompositorQuit: fn() -> (),
        IsFullscreen: fn() -> bool,
        GetCurrentSceneFocusProcess: fn() -> u32,
        GetLastFrameRenderer: fn() -> u32,
        CanRenderScene: fn() -> bool,
        ShowMirrorWindow: fn() -> (),
        HideMirrorWindow: fn() -> (),
        IsMirrorWindowVisible: fn() -> bool,
        CompositorDumpImages: fn() -> (),
        ShouldAppRenderWithLowResources: fn() -> bool,
        ForceInterleavedReprojectionOn: fn(bool) -> (),
        ForceReconnectProcess: fn() -> (),
        SuspendRendering: fn(bool) -> (),
        GetMirrorTextureD3D11: fn(EVREye, *mut c_void, *mut *mut c_void) -> EVRCompositorError,
        ReleaseMirrorTextureD3D11: fn(*mut c_void) -> (),
        GetMirrorTextureGL: fn(EVREye, *mut u32, *mut *mut c_void) -> EVRCompositorError,
        ReleaseSharedGLTexture: fn(u32, *mut c_void) -> bool,
        LockGLSharedTextureForAccess: fn(*mut c_void) -> (),
        UnlockGLSharedTextureForAccess: fn(*mut c_void) -> (),
        GetVulkanInstanceExtensionsRequired: fn(*mut c_char, u32) -> u32,
        GetVulkanDeviceExtensionsRequired: fn(*mut c_void, *mut c_char, u32) -> u32,
        SetExplicitTimingMode: fn(EVRCompositorTimingMode) -> (),
        SubmitExplicitTimingData: fn() -> EVRCompositorError,
        IsMotionSmoothingEnabled: fn() -> bool,
        IsMotionSmoothingSupported: fn() -> bool,
        IsCurrentSceneFocusAppLoading: fn() -> bool,
        SetStageOverride_Async: fn(*const c_char, *const HmdMatrix34_t, *const c_void, u32) -> EVRCompositorError,
        ClearStageOverride: fn() -> (),
        GetCompositorBenchmarkResults: fn(*mut Compositor_BenchmarkResults, u32) -> bool,
        GetLastPosePredictionIDs: fn(*mut u32, *mut u32) -> EVRCompositorError,
        GetPosesForFrame: fn(u32, *mut TrackedDevicePose_t, u32) -> EVRCompositorError,
    ]
);

static COMP_CXX_022: CxxObject<CompositorVTable022> = CxxObject {
    vtable: &CompositorVTable022::INIT,
};
static COMP_CXX_027: CxxObject<CompositorVTable027> = CxxObject {
    vtable: &CompositorVTable027::INIT,
};
static COMP_CXX_028: CxxObject<CompositorVTable028> = CxxObject {
    vtable: &CompositorVTable028::INIT,
};
static COMP_CXX_029: CxxObject<CompositorVTable029> = CxxObject {
    vtable: &CompositorVTable029::INIT,
};

static mut COMP_FNTBL_022: CompositorFnTable022 = CompositorFnTable022::INIT;
static mut COMP_FNTBL_027: CompositorFnTable027 = CompositorFnTable027::INIT;
static mut COMP_FNTBL_028: CompositorFnTable028 = CompositorFnTable028::INIT;
static mut COMP_FNTBL_029: CompositorFnTable029 = CompositorFnTable029::INIT;

pub fn get_cxx(version: &str) -> Result<*mut c_void, EVRInitError> {
    let ptr = match version {
        "IVRCompositor_022" => &COMP_CXX_022 as *const _ as *mut _,
        "IVRCompositor_024" | "IVRCompositor_026" | "IVRCompositor_027" => {
            &COMP_CXX_027 as *const _ as *mut _
        }
        "IVRCompositor_028" => &COMP_CXX_028 as *const _ as *mut _,
        "IVRCompositor_029" => &COMP_CXX_029 as *const _ as *mut _,
        _ => return Err(VRInitError_Init_InterfaceNotFound),
    };
    Ok(ptr)
}

pub fn get_fn_table(version: &str) -> Result<*mut c_void, EVRInitError> {
    let ptr = match version {
        "IVRCompositor_022" => std::ptr::addr_of_mut!(COMP_FNTBL_022).cast(),
        "IVRCompositor_024" | "IVRCompositor_026" | "IVRCompositor_027" => {
            std::ptr::addr_of_mut!(COMP_FNTBL_027).cast()
        }
        "IVRCompositor_028" => std::ptr::addr_of_mut!(COMP_FNTBL_028).cast(),
        "IVRCompositor_029" => std::ptr::addr_of_mut!(COMP_FNTBL_029).cast(),
        _ => return Err(VRInitError_Init_InterfaceNotFound),
    };
    Ok(ptr)
}
