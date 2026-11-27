//! Version-accurate C++ vtables & `FnTable:` implementations for `IVRSettings`, `IVRChaperone`,
//! `IVRApplications`, `IVROverlay`, `IVRRenderModels`, `IVRExtendedDisplay`, and `IVRScreenshots`.

#![allow(non_snake_case, non_camel_case_types)]

use std::collections::HashMap;
use std::ffi::{c_char, c_void};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Mutex, OnceLock};

use crate::abi::*;
use crate::actions_json::HandSide;
use crate::interfaces::{c_str_opt, write_c_str_out, CxxObject};
use crate::math::identity_matrix34;
use crate::overlays::{OverlayRecord, OverlayTransform};
use crate::render_models;
use crate::state::VrClientState;
use crate::{def_dual_vtables, vr_methods};

fn with_overlay<T>(
    state: &VrClientState,
    h: VROverlayHandle_t,
    f: impl FnOnce(&OverlayRecord) -> Result<T, EVROverlayError>,
) -> Result<T, EVROverlayError> {
    let Ok(store) = state.overlays.lock() else {
        return Err(VROverlayError_InvalidHandle);
    };
    let ov = store.get(h)?;
    f(ov)
}

fn with_overlay_mut(
    state: &VrClientState,
    h: VROverlayHandle_t,
    sync: bool,
    f: impl FnOnce(&mut OverlayRecord) -> EVROverlayError,
) -> EVROverlayError {
    let err = {
        let Ok(mut store) = state.overlays.lock() else {
            return VROverlayError_InvalidHandle;
        };
        let Ok(ov) = store.get_mut(h) else {
            return VROverlayError_InvalidHandle;
        };
        f(ov)
    };
    if err == VROverlayError_None && sync {
        state.sync_overlays_to_ipc();
    }
    err
}

/// Backing of a `RenderModel_t` handed out by `LoadRenderModel_Async`. Empty for the
/// controllers, whose meshes live in `render_models` for the life of the process.
#[derive(Default)]
struct OwnedRenderModel {
    _vertices: Box<[RenderModel_Vertex_t]>,
    _indices: Box<[u16]>,
}

/// Backing of a `RenderModel_TextureMap_t`; empty for the controllers (static texels).
#[derive(Default)]
struct OwnedTextureMap {
    _texels: Box<[u8]>,
}

fn render_model_allocs() -> &'static Mutex<HashMap<usize, OwnedRenderModel>> {
    static ALLOCS: OnceLock<Mutex<HashMap<usize, OwnedRenderModel>>> = OnceLock::new();
    ALLOCS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn texture_map_allocs() -> &'static Mutex<HashMap<usize, OwnedTextureMap>> {
    static ALLOCS: OnceLock<Mutex<HashMap<usize, OwnedTextureMap>>> = OnceLock::new();
    ALLOCS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn overlay_view_allocs() -> &'static Mutex<HashMap<usize, usize>> {
    static ALLOCS: OnceLock<Mutex<HashMap<usize, usize>>> = OnceLock::new();
    ALLOCS.get_or_init(|| Mutex::new(HashMap::new()))
}

const HMD_MODEL_NAME: &str = "generic_hmd";
const HMD_HALF_EXTENTS: [f32; 3] = [0.08, 0.05, 0.06];
/// The HMD box keeps a small procedural texture; the controllers use
/// `render_models::{LEFT,RIGHT}_TEXTURE_ID`.
const HMD_TEXTURE_ID: TextureID_t = 0;
const HMD_TEXTURE_SIZE: u16 = 64;

fn append_oriented_box(
    verts: &mut Vec<RenderModel_Vertex_t>,
    indices: &mut Vec<u16>,
    center: [f32; 3],
    [hx, hy, hz]: [f32; 3],
    pitch_rad: f32,
) {
    let (sp, cp) = pitch_rad.sin_cos();
    let rot_x = |[x, y, z]: [f32; 3]| -> [f32; 3] { [x, y * cp - z * sp, y * sp + z * cp] };
    let faces: [([f32; 3], [[f32; 3]; 4]); 6] = [
        (
            [0.0, 0.0, 1.0],
            [[-hx, -hy, hz], [hx, -hy, hz], [hx, hy, hz], [-hx, hy, hz]],
        ),
        (
            [0.0, 0.0, -1.0],
            [
                [hx, -hy, -hz],
                [-hx, -hy, -hz],
                [-hx, hy, -hz],
                [hx, hy, -hz],
            ],
        ),
        (
            [1.0, 0.0, 0.0],
            [[hx, -hy, hz], [hx, -hy, -hz], [hx, hy, -hz], [hx, hy, hz]],
        ),
        (
            [-1.0, 0.0, 0.0],
            [
                [-hx, -hy, -hz],
                [-hx, -hy, hz],
                [-hx, hy, hz],
                [-hx, hy, -hz],
            ],
        ),
        (
            [0.0, 1.0, 0.0],
            [[-hx, hy, hz], [hx, hy, hz], [hx, hy, -hz], [-hx, hy, -hz]],
        ),
        (
            [0.0, -1.0, 0.0],
            [
                [-hx, -hy, -hz],
                [hx, -hy, -hz],
                [hx, -hy, hz],
                [-hx, -hy, hz],
            ],
        ),
    ];
    let uvs = [[0.0_f32, 0.0], [1.0, 0.0], [1.0, 1.0], [0.0, 1.0]];
    for (normal, corners) in faces {
        let base = verts.len() as u16;
        let rn = rot_x(normal);
        for (corner, uv) in corners.into_iter().zip(uvs) {
            let rc = rot_x(corner);
            verts.push(RenderModel_Vertex_t {
                vPosition: HmdVector3_t {
                    v: [rc[0] + center[0], rc[1] + center[1], rc[2] + center[2]],
                },
                vNormal: HmdVector3_t { v: rn },
                rfTextureCoord: uv,
            });
        }
        indices.extend_from_slice(&[base, base + 1, base + 2, base, base + 2, base + 3]);
    }
}

fn build_box_mesh(half_extents: [f32; 3]) -> (Box<[RenderModel_Vertex_t]>, Box<[u16]>) {
    let mut verts = Vec::with_capacity(24);
    let mut indices = Vec::with_capacity(36);
    append_oriented_box(&mut verts, &mut indices, [0.0, 0.0, 0.0], half_extents, 0.0);
    (verts.into_boxed_slice(), indices.into_boxed_slice())
}

fn build_hmd_rgba_texture(width: u16, height: u16) -> Box<[u8]> {
    let mut texels = Vec::with_capacity(usize::from(width) * usize::from(height) * 4);
    for y in 0..height {
        for x in 0..width {
            let border = x < 4 || x >= width - 4 || y < 4 || y >= height - 4;
            let accent = (10..14).contains(&y) || (y >= height - 14 && y < height - 10);
            let rgba = if border {
                [24_u8, 26, 31, 255]
            } else if accent {
                [68, 74, 86, 255]
            } else {
                [38, 41, 48, 255]
            };
            texels.extend_from_slice(&rgba);
        }
    }
    texels.into_boxed_slice()
}

/// State of a component that never moves (the HMD box).
fn static_component_state() -> RenderModel_ComponentState_t {
    RenderModel_ComponentState_t {
        mTrackingToComponentRenderModel: identity_matrix34(),
        mTrackingToComponentLocal: identity_matrix34(),
        uProperties: VRComponentProperty_IsVisible | VRComponentProperty_IsStatic,
    }
}

/// Animated controller component. The mesh is already in the device frame, so both matrices
/// are the response motion (identity at rest); the components have no attach points of their own.
fn controller_component_state(
    comp: &render_models::Component,
    input: &render_models::ControllerInput,
) -> RenderModel_ComponentState_t {
    let xf = comp.transform(input);
    RenderModel_ComponentState_t {
        mTrackingToComponentRenderModel: xf,
        mTrackingToComponentLocal: xf,
        uProperties: render_models::component_properties(comp, input),
    }
}

fn set_settings_err(pe: *mut EVRSettingsError, code: EVRSettingsError) {
    if !pe.is_null() {
        // SAFETY: caller provides writable error pointer when non-null.
        unsafe { *pe = code };
    }
}

vr_methods! {
    // --- IVRSettings ---
    fn GetSettingsErrorNameFromEnum(_state: &VrClientState, eError: EVRSettingsError) -> *const c_char {
        match eError {
            VRSettingsError_None => c"VRSettingsError_None".as_ptr(),
            VRSettingsError_ReadFailed => c"VRSettingsError_ReadFailed".as_ptr(),
            VRSettingsError_UnsetSettingHasNoDefault => c"VRSettingsError_UnsetSettingHasNoDefault".as_ptr(),
            _ => c"VRSettingsError_Unknown".as_ptr(),
        }
    }

    fn Sync(_state: &VrClientState, _bForce: bool, peError: *mut EVRSettingsError) -> bool {
        set_settings_err(peError, VRSettingsError_None);
        true
    }

    fn SetBool(state: &VrClientState, pchSection: *const c_char, pchSettingsKey: *const c_char, bValue: bool, peError: *mut EVRSettingsError) -> () {
        // SAFETY: caller provides NUL-terminated section/key strings.
        if let (Some(sec), Some(key)) = unsafe { (c_str_opt(pchSection), c_str_opt(pchSettingsKey)) } {
            state.settings_set_bool(sec, key, bValue);
            set_settings_err(peError, VRSettingsError_None);
        } else {
            set_settings_err(peError, VRSettingsError_ReadFailed);
        }
    }

    fn SetInt32(state: &VrClientState, pchSection: *const c_char, pchSettingsKey: *const c_char, nValue: i32, peError: *mut EVRSettingsError) -> () {
        // SAFETY: caller provides NUL-terminated section/key strings.
        if let (Some(sec), Some(key)) = unsafe { (c_str_opt(pchSection), c_str_opt(pchSettingsKey)) } {
            state.settings_set_int32(sec, key, nValue);
            set_settings_err(peError, VRSettingsError_None);
        } else {
            set_settings_err(peError, VRSettingsError_ReadFailed);
        }
    }

    fn SetFloat(state: &VrClientState, pchSection: *const c_char, pchSettingsKey: *const c_char, flValue: f32, peError: *mut EVRSettingsError) -> () {
        // SAFETY: caller provides NUL-terminated section/key strings.
        if let (Some(sec), Some(key)) = unsafe { (c_str_opt(pchSection), c_str_opt(pchSettingsKey)) } {
            state.settings_set_float(sec, key, flValue);
            set_settings_err(peError, VRSettingsError_None);
        } else {
            set_settings_err(peError, VRSettingsError_ReadFailed);
        }
    }

    fn SetString(state: &VrClientState, pchSection: *const c_char, pchSettingsKey: *const c_char, pchValue: *const c_char, peError: *mut EVRSettingsError) -> () {
        // SAFETY: caller provides NUL-terminated section/key/value strings.
        if let (Some(sec), Some(key), Some(val)) = unsafe {
            (c_str_opt(pchSection), c_str_opt(pchSettingsKey), c_str_opt(pchValue))
        } {
            state.settings_set_string(sec, key, val);
            set_settings_err(peError, VRSettingsError_None);
        } else {
            set_settings_err(peError, VRSettingsError_ReadFailed);
        }
    }

    fn GetBool(state: &VrClientState, pchSection: *const c_char, pchSettingsKey: *const c_char, peError: *mut EVRSettingsError) -> bool {
        // SAFETY: caller provides NUL-terminated strings.
        let (Some(sec), Some(key)) = (unsafe { (c_str_opt(pchSection), c_str_opt(pchSettingsKey)) }) else {
            set_settings_err(peError, VRSettingsError_ReadFailed);
            return false;
        };
        match state.settings_get_bool(sec, key) {
            Ok(v) => {
                set_settings_err(peError, VRSettingsError_None);
                v
            }
            Err(e) => {
                set_settings_err(peError, e);
                false
            }
        }
    }

    fn GetInt32(state: &VrClientState, pchSection: *const c_char, pchSettingsKey: *const c_char, peError: *mut EVRSettingsError) -> i32 {
        // SAFETY: caller provides NUL-terminated strings.
        let (Some(sec), Some(key)) = (unsafe { (c_str_opt(pchSection), c_str_opt(pchSettingsKey)) }) else {
            set_settings_err(peError, VRSettingsError_ReadFailed);
            return 0;
        };
        match state.settings_get_int32(sec, key) {
            Ok(v) => {
                set_settings_err(peError, VRSettingsError_None);
                v
            }
            Err(e) => {
                set_settings_err(peError, e);
                0
            }
        }
    }

    fn GetFloat(state: &VrClientState, pchSection: *const c_char, pchSettingsKey: *const c_char, peError: *mut EVRSettingsError) -> f32 {
        // SAFETY: caller provides NUL-terminated strings.
        let (Some(sec), Some(key)) = (unsafe { (c_str_opt(pchSection), c_str_opt(pchSettingsKey)) }) else {
            set_settings_err(peError, VRSettingsError_ReadFailed);
            return 0.0;
        };
        match state.settings_get_float(sec, key) {
            Ok(v) => {
                set_settings_err(peError, VRSettingsError_None);
                v
            }
            Err(e) => {
                set_settings_err(peError, e);
                0.0
            }
        }
    }

    fn GetString(state: &VrClientState, pchSection: *const c_char, pchSettingsKey: *const c_char, pchValue: *mut c_char, unValueLen: u32, peError: *mut EVRSettingsError) -> () {
        // SAFETY: caller provides NUL-terminated strings.
        let (Some(sec), Some(key)) = (unsafe { (c_str_opt(pchSection), c_str_opt(pchSettingsKey)) }) else {
            write_c_str_out(pchValue, unValueLen, "");
            set_settings_err(peError, VRSettingsError_ReadFailed);
            return;
        };
        match state.settings_get_string(sec, key) {
            Ok(v) => {
                write_c_str_out(pchValue, unValueLen, &v);
                set_settings_err(peError, VRSettingsError_None);
            }
            Err(e) => {
                write_c_str_out(pchValue, unValueLen, "");
                set_settings_err(peError, e);
            }
        }
    }

    fn RemoveSection(_state: &VrClientState, _pchSection: *const c_char, peError: *mut EVRSettingsError) -> () {
        set_settings_err(peError, VRSettingsError_None);
    }

    fn RemoveKeyInSection(_state: &VrClientState, _pchSection: *const c_char, _pchSettingsKey: *const c_char, peError: *mut EVRSettingsError) -> () {
        set_settings_err(peError, VRSettingsError_None);
    }

    // --- IVRChaperone ---
    fn GetCalibrationState(_state: &VrClientState) -> ChaperoneCalibrationState {
        ChaperoneCalibrationState_OK
    }

    fn GetPlayAreaSize(_state: &VrClientState, pSizeX: *mut f32, pSizeZ: *mut f32) -> bool {
        if !pSizeX.is_null() {
            // SAFETY: caller provides writable f32.
            unsafe { *pSizeX = 2.5 };
        }
        if !pSizeZ.is_null() {
            // SAFETY: caller provides writable f32.
            unsafe { *pSizeZ = 2.5 };
        }
        true
    }

    fn GetPlayAreaRect(_state: &VrClientState, rect: *mut HmdQuad_t) -> bool {
        if !rect.is_null() {
            let hx = 1.25_f32;
            let hz = 1.25_f32;
            // SAFETY: caller provides writable HmdQuad_t.
            unsafe {
                *rect = HmdQuad_t {
                    vCorners: [
                        HmdVector3_t { v: [hx, 0.0, -hz] },
                        HmdVector3_t { v: [hx, 0.0, hz] },
                        HmdVector3_t { v: [-hx, 0.0, hz] },
                        HmdVector3_t { v: [-hx, 0.0, -hz] },
                    ],
                };
            }
        }
        true
    }

    fn ReloadInfo(_state: &VrClientState) -> () {}
    fn SetSceneColor(_state: &VrClientState, _color: HmdColor_t) -> () {}

    fn GetBoundsColor(
        _state: &VrClientState,
        pOutputColorArray: *mut HmdColor_t,
        nNumOutputColors: i32,
        _flCollisionBoundsFadeDistance: f32,
        pOutputCameraColor: *mut HmdColor_t
    ) -> () {
        let cyan = HmdColor_t { r: 0.0, g: 0.7, b: 1.0, a: 0.5 };
        if !pOutputColorArray.is_null() && nNumOutputColors > 0 {
            // SAFETY: caller provides `nNumOutputColors` writable HmdColor_t elements.
            let slice = unsafe { std::slice::from_raw_parts_mut(pOutputColorArray, nNumOutputColors as usize) };
            slice.fill(cyan);
        }
        if !pOutputCameraColor.is_null() {
            // SAFETY: caller provides writable HmdColor_t.
            unsafe { *pOutputCameraColor = cyan };
        }
    }

    fn AreBoundsVisible(_state: &VrClientState) -> bool {
        false
    }

    fn ForceBoundsVisible(_state: &VrClientState, _bForce: bool) -> () {}
    fn ResetZeroPose(_state: &VrClientState, _eTrackingUniverseOrigin: ETrackingUniverseOrigin) -> () {}

    // --- IVRApplications ---
    fn AddApplicationManifest(_state: &VrClientState, p: *const c_char, t: bool) -> EVRApplicationError {
        if std::env::var_os("SNAILXR_LOG").is_some_and(|v| v != "0") {
            let path = unsafe { c_str_opt(p) }.unwrap_or("<null>");
            eprintln!("[snail-vrclient] IVRApplications::AddApplicationManifest path={path:?} temp={t}");
        }
        VRApplicationError_None
    }
    fn RemoveApplicationManifest(_state: &VrClientState, _p: *const c_char) -> EVRApplicationError { VRApplicationError_None }
    fn IsApplicationInstalled(_state: &VrClientState, k: *const c_char) -> bool {
        if std::env::var_os("SNAILXR_LOG").is_some_and(|v| v != "0") {
            static LOG_CNT: AtomicU32 = AtomicU32::new(0);
            if LOG_CNT.fetch_add(1, Ordering::Relaxed) < 8 {
                let key = unsafe { c_str_opt(k) }.unwrap_or("<null>");
                eprintln!("[snail-vrclient] IVRApplications::IsApplicationInstalled key={key:?} -> false");
            }
        }
        false
    }
    fn GetApplicationCount(_state: &VrClientState) -> u32 { 0 }
    fn GetApplicationKeyByIndex(_state: &VrClientState, _idx: u32, buf: *mut c_char, len: u32) -> EVRApplicationError {
        write_c_str_out(buf, len, "");
        VRApplicationError_UnknownApplication
    }
    fn GetApplicationKeyByProcessId(_state: &VrClientState, _pid: u32, buf: *mut c_char, len: u32) -> EVRApplicationError {
        write_c_str_out(buf, len, "snailxr.app");
        VRApplicationError_None
    }
    fn LaunchApplication(_state: &VrClientState, _k: *const c_char) -> EVRApplicationError { VRApplicationError_None }
    fn LaunchTemplateApplication(_state: &VrClientState, _t: *const c_char, _n: *const c_char, _k: *const c_void, _c: u32) -> EVRApplicationError { VRApplicationError_None }
    fn LaunchApplicationFromMimeType(_state: &VrClientState, _m: *const c_char, _a: *const c_char) -> EVRApplicationError { VRApplicationError_None }
    fn LaunchDashboardOverlay(_state: &VrClientState, _k: *const c_char) -> EVRApplicationError { VRApplicationError_None }
    fn CancelApplicationLaunch(_state: &VrClientState, _k: *const c_char) -> bool { false }
    fn IdentifyApplication(_state: &VrClientState, pid: u32, k: *const c_char) -> EVRApplicationError {
        if std::env::var_os("SNAILXR_LOG").is_some_and(|v| v != "0") {
            let key = unsafe { c_str_opt(k) }.unwrap_or("<null>");
            eprintln!("[snail-vrclient] IVRApplications::IdentifyApplication pid={pid} key={key:?}");
        }
        VRApplicationError_None
    }
    fn GetApplicationProcessId(_state: &VrClientState, _k: *const c_char) -> u32 { 0 }
    fn GetApplicationsErrorNameFromEnum(_state: &VrClientState, e: EVRApplicationError) -> *const c_char {
        if e == VRApplicationError_None { c"VRApplicationError_None".as_ptr() } else { c"VRApplicationError_Unknown".as_ptr() }
    }
    fn GetApplicationPropertyString(_state: &VrClientState, _k: *const c_char, _p: EVRApplicationProperty, buf: *mut c_char, len: u32, pe: *mut EVRApplicationError) -> u32 {
        write_c_str_out(buf, len, "");
        if !pe.is_null() { unsafe { *pe = VRApplicationError_PropertyNotSet }; }
        0
    }
    fn GetApplicationPropertyBool(_state: &VrClientState, _k: *const c_char, _p: EVRApplicationProperty, pe: *mut EVRApplicationError) -> bool {
        if !pe.is_null() { unsafe { *pe = VRApplicationError_PropertyNotSet }; }
        false
    }
    fn GetApplicationPropertyUint64(_state: &VrClientState, _k: *const c_char, _p: EVRApplicationProperty, pe: *mut EVRApplicationError) -> u64 {
        if !pe.is_null() { unsafe { *pe = VRApplicationError_PropertyNotSet }; }
        0
    }
    fn SetApplicationAutoLaunch(_state: &VrClientState, _k: *const c_char, _b: bool) -> EVRApplicationError { VRApplicationError_None }
    fn GetApplicationAutoLaunch(_state: &VrClientState, _k: *const c_char) -> bool { false }
    fn SetDefaultApplicationForMimeType(_state: &VrClientState, _k: *const c_char, _m: *const c_char) -> EVRApplicationError { VRApplicationError_None }
    fn GetDefaultApplicationForMimeType(_state: &VrClientState, _m: *const c_char, buf: *mut c_char, len: u32) -> bool {
        write_c_str_out(buf, len, "");
        false
    }
    fn GetApplicationSupportedMimeTypes(_state: &VrClientState, _k: *const c_char, buf: *mut c_char, len: u32) -> bool {
        write_c_str_out(buf, len, "");
        false
    }
    fn GetApplicationsThatSupportMimeType(_state: &VrClientState, _m: *const c_char, buf: *mut c_char, len: u32) -> u32 {
        write_c_str_out(buf, len, "");
        0
    }
    fn GetApplicationLaunchArguments(_state: &VrClientState, _h: u32, buf: *mut c_char, len: u32) -> u32 {
        write_c_str_out(buf, len, "");
        0
    }
    fn GetStartingApplication(_state: &VrClientState, buf: *mut c_char, len: u32) -> EVRApplicationError {
        write_c_str_out(buf, len, "");
        VRApplicationError_None
    }
    fn GetSceneApplicationState(_state: &VrClientState) -> EVRSceneApplicationState { EVRSceneApplicationState_Running }
    fn PerformApplicationPrelaunchCheck(_state: &VrClientState, _k: *const c_char) -> EVRApplicationError { VRApplicationError_None }
    fn GetSceneApplicationStateNameFromEnum(_state: &VrClientState, _s: EVRSceneApplicationState) -> *const c_char {
        c"Running".as_ptr()
    }
    fn LaunchInternalProcess(_state: &VrClientState, _b: *const c_char, _a: *const c_char, _w: *const c_char) -> EVRApplicationError { VRApplicationError_None }
    fn RegisterSubprocess(_state: &VrClientState, _pid: u32) -> EVRApplicationError { VRApplicationError_None }
    fn GetCurrentSceneProcessId(_state: &VrClientState) -> u32 { std::process::id() }

    // --- IVROverlay ---
    fn FindOverlay(state: &VrClientState, pchOverlayKey: *const c_char, pOverlayHandle: *mut VROverlayHandle_t) -> EVROverlayError {
        if !pOverlayHandle.is_null() {
            // SAFETY: caller provides writable handle out pointer.
            unsafe { *pOverlayHandle = K_INVALID_OVERLAY_HANDLE };
        }
        // SAFETY: `pchOverlayKey` is NUL-terminated when non-null.
        let Some(key) = (unsafe { c_str_opt(pchOverlayKey) }) else {
            return VROverlayError_InvalidParameter;
        };
        let Ok(store) = state.overlays.lock() else {
            return VROverlayError_UnknownOverlay;
        };
        if let Some(h) = store.find(key) {
            if !pOverlayHandle.is_null() {
                // SAFETY: caller checked pointer non-null above.
                unsafe { *pOverlayHandle = h };
            }
            VROverlayError_None
        } else {
            VROverlayError_UnknownOverlay
        }
    }
    fn CreateOverlay(state: &VrClientState, pchOverlayKey: *const c_char, pchOverlayName: *const c_char, pOverlayHandle: *mut VROverlayHandle_t) -> EVROverlayError {
        if pOverlayHandle.is_null() {
            return VROverlayError_InvalidParameter;
        }
        // SAFETY: key/name strings are NUL-terminated when non-null.
        let Some(key) = (unsafe { c_str_opt(pchOverlayKey) }) else {
            return VROverlayError_InvalidParameter;
        };
        // SAFETY: name pointer when non-null is NUL-terminated.
        let name = unsafe { c_str_opt(pchOverlayName) }.unwrap_or(key);
        let Ok(mut store) = state.overlays.lock() else {
            return VROverlayError_InvalidHandle;
        };
        match store.create(K_INVALID_OVERLAY_HANDLE, key, name) {
            Ok(h) => {
                // SAFETY: `pOverlayHandle` validated non-null above.
                unsafe { *pOverlayHandle = h };
                VROverlayError_None
            }
            Err(e) => {
                // SAFETY: `pOverlayHandle` validated non-null above.
                unsafe { *pOverlayHandle = K_INVALID_OVERLAY_HANDLE };
                e
            }
        }
    }
    fn CreateSubviewOverlay(state: &VrClientState, ulParentOverlayHandle: VROverlayHandle_t, pchOverlayKey: *const c_char, pchOverlayName: *const c_char, pOverlayHandle: *mut VROverlayHandle_t) -> EVROverlayError {
        if pOverlayHandle.is_null() {
            return VROverlayError_InvalidParameter;
        }
        // SAFETY: key/name strings are NUL-terminated when non-null.
        let Some(key) = (unsafe { c_str_opt(pchOverlayKey) }) else {
            return VROverlayError_InvalidParameter;
        };
        // SAFETY: name pointer when non-null is NUL-terminated.
        let name = unsafe { c_str_opt(pchOverlayName) }.unwrap_or(key);
        let Ok(mut store) = state.overlays.lock() else {
            return VROverlayError_InvalidHandle;
        };
        match store.create(ulParentOverlayHandle, key, name) {
            Ok(h) => {
                // SAFETY: `pOverlayHandle` validated non-null above.
                unsafe { *pOverlayHandle = h };
                VROverlayError_None
            }
            Err(e) => {
                // SAFETY: `pOverlayHandle` validated non-null above.
                unsafe { *pOverlayHandle = K_INVALID_OVERLAY_HANDLE };
                e
            }
        }
    }
    fn DestroyOverlay(state: &VrClientState, h: VROverlayHandle_t) -> EVROverlayError {
        state.destroy_overlay(h)
    }
    fn GetOverlayKey(state: &VrClientState, h: VROverlayHandle_t, buf: *mut c_char, len: u32, pe: *mut EVROverlayError) -> u32 {
        match with_overlay(state, h, |ov| Ok(ov.key.clone())) {
            Ok(k) => {
                let req = write_c_str_out(buf, len, &k);
                let err = if len < req { VROverlayError_ArrayTooSmall } else { VROverlayError_None };
                if !pe.is_null() { unsafe { *pe = err }; }
                req
            }
            Err(e) => {
                if !pe.is_null() { unsafe { *pe = e }; }
                write_c_str_out(buf, len, "");
                0
            }
        }
    }
    fn GetOverlayName(state: &VrClientState, h: VROverlayHandle_t, buf: *mut c_char, len: u32, pe: *mut EVROverlayError) -> u32 {
        match with_overlay(state, h, |ov| Ok(ov.name.clone())) {
            Ok(n) => {
                let req = write_c_str_out(buf, len, &n);
                let err = if len < req { VROverlayError_ArrayTooSmall } else { VROverlayError_None };
                if !pe.is_null() { unsafe { *pe = err }; }
                req
            }
            Err(e) => {
                if !pe.is_null() { unsafe { *pe = e }; }
                write_c_str_out(buf, len, "");
                0
            }
        }
    }
    fn SetOverlayName(state: &VrClientState, h: VROverlayHandle_t, pchName: *const c_char) -> EVROverlayError {
        // SAFETY: `pchName` is NUL-terminated when non-null.
        let Some(name) = (unsafe { c_str_opt(pchName) }) else {
            return VROverlayError_InvalidParameter;
        };
        with_overlay_mut(state, h, false, |ov| {
            ov.name = name.to_owned();
            VROverlayError_None
        })
    }
    fn GetOverlayImageData(_state: &VrClientState, _h: VROverlayHandle_t, _b: *mut c_void, _s: u32, _w: *mut u32, _ht: *mut u32) -> EVROverlayError { VROverlayError_ArrayTooSmall }
    fn GetOverlayErrorNameFromEnum(_state: &VrClientState, e: EVROverlayError) -> *const c_char {
        match e {
            VROverlayError_None => c"VROverlayError_None".as_ptr(),
            VROverlayError_UnknownOverlay => c"VROverlayError_UnknownOverlay".as_ptr(),
            VROverlayError_InvalidHandle => c"VROverlayError_InvalidHandle".as_ptr(),
            VROverlayError_KeyInUse => c"VROverlayError_KeyInUse".as_ptr(),
            VROverlayError_WrongTransformType => c"VROverlayError_WrongTransformType".as_ptr(),
            VROverlayError_InvalidParameter => c"VROverlayError_InvalidParameter".as_ptr(),
            VROverlayError_InvalidTexture => c"VROverlayError_InvalidTexture".as_ptr(),
            _ => c"VROverlayError_Unknown".as_ptr(),
        }
    }
    fn SetOverlayRenderingPid(state: &VrClientState, h: VROverlayHandle_t, pid: u32) -> EVROverlayError {
        with_overlay_mut(state, h, false, |ov| {
            ov.rendering_pid = pid;
            VROverlayError_None
        })
    }
    fn GetOverlayRenderingPid(state: &VrClientState, h: VROverlayHandle_t) -> u32 {
        with_overlay(state, h, |ov| Ok(ov.rendering_pid)).unwrap_or(0)
    }
    fn SetOverlayFlag(state: &VrClientState, h: VROverlayHandle_t, flag: VROverlayFlags, enabled: bool) -> EVROverlayError {
        with_overlay_mut(state, h, true, |ov| {
            let bit = 1_u32.checked_shl(flag as u32).unwrap_or(0);
            if enabled { ov.flags |= bit; } else { ov.flags &= !bit; }
            VROverlayError_None
        })
    }
    fn GetOverlayFlag(state: &VrClientState, h: VROverlayHandle_t, flag: VROverlayFlags, pb: *mut bool) -> EVROverlayError {
        if pb.is_null() {
            return VROverlayError_InvalidParameter;
        }
        match with_overlay(state, h, |ov| {
            let bit = 1_u32.checked_shl(flag as u32).unwrap_or(0);
            Ok((ov.flags & bit) != 0)
        }) {
            Ok(val) => { unsafe { *pb = val }; VROverlayError_None }
            Err(e) => e,
        }
    }
    fn GetOverlayFlags(state: &VrClientState, h: VROverlayHandle_t, pf: *mut u32) -> EVROverlayError {
        if pf.is_null() {
            return VROverlayError_InvalidParameter;
        }
        match with_overlay(state, h, |ov| Ok(ov.flags)) {
            Ok(flags) => { unsafe { *pf = flags }; VROverlayError_None }
            Err(e) => e,
        }
    }
    fn SetOverlayColor(state: &VrClientState, h: VROverlayHandle_t, r: f32, g: f32, b: f32) -> EVROverlayError {
        with_overlay_mut(state, h, true, |ov| {
            ov.color = [r.clamp(0.0, 1.0), g.clamp(0.0, 1.0), b.clamp(0.0, 1.0)];
            VROverlayError_None
        })
    }
    fn GetOverlayColor(state: &VrClientState, h: VROverlayHandle_t, r: *mut f32, g: *mut f32, b: *mut f32) -> EVROverlayError {
        match with_overlay(state, h, |ov| Ok(ov.color)) {
            Ok(c) => {
                if !r.is_null() { unsafe { *r = c[0] }; }
                if !g.is_null() { unsafe { *g = c[1] }; }
                if !b.is_null() { unsafe { *b = c[2] }; }
                VROverlayError_None
            }
            Err(e) => e,
        }
    }
    fn SetOverlayAlpha(state: &VrClientState, h: VROverlayHandle_t, a: f32) -> EVROverlayError {
        with_overlay_mut(state, h, true, |ov| {
            ov.alpha = if a.is_finite() { a.clamp(0.0, 1.0) } else { 1.0 };
            VROverlayError_None
        })
    }
    fn GetOverlayAlpha(state: &VrClientState, h: VROverlayHandle_t, a: *mut f32) -> EVROverlayError {
        if a.is_null() {
            return VROverlayError_InvalidParameter;
        }
        match with_overlay(state, h, |ov| Ok(ov.alpha)) {
            Ok(v) => { unsafe { *a = v }; VROverlayError_None }
            Err(e) => e,
        }
    }
    fn SetOverlayTexelAspect(state: &VrClientState, h: VROverlayHandle_t, aspect: f32) -> EVROverlayError {
        if !aspect.is_finite() || aspect <= 0.0 {
            return VROverlayError_InvalidParameter;
        }
        with_overlay_mut(state, h, true, |ov| {
            ov.texel_aspect = aspect;
            VROverlayError_None
        })
    }
    fn GetOverlayTexelAspect(state: &VrClientState, h: VROverlayHandle_t, a: *mut f32) -> EVROverlayError {
        if a.is_null() {
            return VROverlayError_InvalidParameter;
        }
        match with_overlay(state, h, |ov| Ok(ov.texel_aspect)) {
            Ok(v) => { unsafe { *a = v }; VROverlayError_None }
            Err(e) => e,
        }
    }
    fn SetOverlaySortOrder(state: &VrClientState, h: VROverlayHandle_t, s: u32) -> EVROverlayError {
        with_overlay_mut(state, h, true, |ov| {
            ov.sort_order = s;
            VROverlayError_None
        })
    }
    fn GetOverlaySortOrder(state: &VrClientState, h: VROverlayHandle_t, s: *mut u32) -> EVROverlayError {
        if s.is_null() {
            return VROverlayError_InvalidParameter;
        }
        match with_overlay(state, h, |ov| Ok(ov.sort_order)) {
            Ok(v) => { unsafe { *s = v }; VROverlayError_None }
            Err(e) => e,
        }
    }
    fn SetOverlayWidthInMeters(state: &VrClientState, h: VROverlayHandle_t, w: f32) -> EVROverlayError {
        if !w.is_finite() || w <= 0.0 {
            return VROverlayError_InvalidParameter;
        }
        with_overlay_mut(state, h, true, |ov| {
            ov.width_meters = w;
            VROverlayError_None
        })
    }
    fn GetOverlayWidthInMeters(state: &VrClientState, h: VROverlayHandle_t, w: *mut f32) -> EVROverlayError {
        if w.is_null() {
            return VROverlayError_InvalidParameter;
        }
        match with_overlay(state, h, |ov| Ok(ov.width_meters)) {
            Ok(v) => { unsafe { *w = v }; VROverlayError_None }
            Err(e) => e,
        }
    }
    fn SetOverlayCurvature(state: &VrClientState, h: VROverlayHandle_t, c: f32) -> EVROverlayError {
        with_overlay_mut(state, h, false, |ov| {
            ov.curvature = c;
            VROverlayError_None
        })
    }
    fn GetOverlayCurvature(state: &VrClientState, h: VROverlayHandle_t, c: *mut f32) -> EVROverlayError {
        if c.is_null() {
            return VROverlayError_InvalidParameter;
        }
        match with_overlay(state, h, |ov| Ok(ov.curvature)) {
            Ok(v) => { unsafe { *c = v }; VROverlayError_None }
            Err(e) => e,
        }
    }
    fn SetOverlayPreCurvePitch(state: &VrClientState, h: VROverlayHandle_t, r: f32) -> EVROverlayError {
        with_overlay_mut(state, h, false, |ov| {
            ov.pre_curve_pitch = r;
            VROverlayError_None
        })
    }
    fn GetOverlayPreCurvePitch(state: &VrClientState, h: VROverlayHandle_t, r: *mut f32) -> EVROverlayError {
        if r.is_null() {
            return VROverlayError_InvalidParameter;
        }
        match with_overlay(state, h, |ov| Ok(ov.pre_curve_pitch)) {
            Ok(v) => { unsafe { *r = v }; VROverlayError_None }
            Err(e) => e,
        }
    }
    fn SetOverlayTextureColorSpace(state: &VrClientState, h: VROverlayHandle_t, cs: EColorSpace) -> EVROverlayError {
        with_overlay_mut(state, h, false, |ov| {
            ov.color_space = cs;
            VROverlayError_None
        })
    }
    fn GetOverlayTextureColorSpace(state: &VrClientState, h: VROverlayHandle_t, cs: *mut EColorSpace) -> EVROverlayError {
        if cs.is_null() {
            return VROverlayError_InvalidParameter;
        }
        match with_overlay(state, h, |ov| Ok(ov.color_space)) {
            Ok(v) => { unsafe { *cs = v }; VROverlayError_None }
            Err(e) => e,
        }
    }
    fn SetOverlayTextureBounds(state: &VrClientState, h: VROverlayHandle_t, b: *const VRTextureBounds_t) -> EVROverlayError {
        if b.is_null() {
            return VROverlayError_InvalidParameter;
        }
        // SAFETY: `b` validated non-null above.
        let bounds = unsafe { *b };
        with_overlay_mut(state, h, true, |ov| {
            ov.tex_bounds = bounds;
            VROverlayError_None
        })
    }
    fn GetOverlayTextureBounds(state: &VrClientState, h: VROverlayHandle_t, b: *mut VRTextureBounds_t) -> EVROverlayError {
        if b.is_null() {
            return VROverlayError_InvalidParameter;
        }
        match with_overlay(state, h, |ov| Ok(ov.tex_bounds)) {
            Ok(v) => { unsafe { *b = v }; VROverlayError_None }
            Err(e) => e,
        }
    }
    fn GetOverlayTransformType(state: &VrClientState, h: VROverlayHandle_t, t: *mut VROverlayTransformType) -> EVROverlayError {
        if t.is_null() {
            return VROverlayError_InvalidParameter;
        }
        match with_overlay(state, h, |ov| Ok(ov.transform_type())) {
            Ok(v) => { unsafe { *t = v }; VROverlayError_None }
            Err(e) => e,
        }
    }
    fn SetOverlayTransformAbsolute(state: &VrClientState, h: VROverlayHandle_t, origin: ETrackingUniverseOrigin, m: *const HmdMatrix34_t) -> EVROverlayError {
        if m.is_null() {
            return VROverlayError_InvalidParameter;
        }
        // SAFETY: `m` checked non-null.
        let matrix = unsafe { *m };
        with_overlay_mut(state, h, true, |ov| {
            ov.transform = OverlayTransform::Absolute { origin, matrix };
            VROverlayError_None
        })
    }
    fn GetOverlayTransformAbsolute(state: &VrClientState, h: VROverlayHandle_t, o: *mut ETrackingUniverseOrigin, m: *mut HmdMatrix34_t) -> EVROverlayError {
        match with_overlay(state, h, |ov| match &ov.transform {
            OverlayTransform::Absolute { origin, matrix } => Ok((*origin, *matrix)),
            _ => Err(VROverlayError_WrongTransformType),
        }) {
            Ok((origin, matrix)) => {
                if !o.is_null() { unsafe { *o = origin }; }
                if !m.is_null() { unsafe { *m = matrix }; }
                VROverlayError_None
            }
            Err(e) => e,
        }
    }
    fn SetOverlayTransformTrackedDeviceRelative(state: &VrClientState, h: VROverlayHandle_t, device: TrackedDeviceIndex_t, m: *const HmdMatrix34_t) -> EVROverlayError {
        if m.is_null() {
            return VROverlayError_InvalidParameter;
        }
        // SAFETY: `m` checked non-null.
        let matrix = unsafe { *m };
        with_overlay_mut(state, h, true, |ov| {
            ov.transform = OverlayTransform::TrackedDeviceRelative { device, matrix };
            VROverlayError_None
        })
    }
    fn GetOverlayTransformTrackedDeviceRelative(state: &VrClientState, h: VROverlayHandle_t, d: *mut TrackedDeviceIndex_t, m: *mut HmdMatrix34_t) -> EVROverlayError {
        match with_overlay(state, h, |ov| match &ov.transform {
            OverlayTransform::TrackedDeviceRelative { device, matrix } => Ok((*device, *matrix)),
            _ => Err(VROverlayError_WrongTransformType),
        }) {
            Ok((device, matrix)) => {
                if !d.is_null() { unsafe { *d = device }; }
                if !m.is_null() { unsafe { *m = matrix }; }
                VROverlayError_None
            }
            Err(e) => e,
        }
    }
    fn SetOverlayTransformTrackedDeviceComponent(state: &VrClientState, h: VROverlayHandle_t, device: TrackedDeviceIndex_t, c: *const c_char) -> EVROverlayError {
        // SAFETY: `c` is NUL-terminated when non-null.
        let component = unsafe { c_str_opt(c) }.unwrap_or("body").to_owned();
        with_overlay_mut(state, h, true, |ov| {
            ov.transform = OverlayTransform::TrackedDeviceComponent { device, component };
            VROverlayError_None
        })
    }
    fn GetOverlayTransformTrackedDeviceComponent(state: &VrClientState, h: VROverlayHandle_t, d: *mut TrackedDeviceIndex_t, buf: *mut c_char, len: u32) -> EVROverlayError {
        match with_overlay(state, h, |ov| match &ov.transform {
            OverlayTransform::TrackedDeviceComponent { device, component } => Ok((*device, component.clone())),
            _ => Err(VROverlayError_WrongTransformType),
        }) {
            Ok((device, comp)) => {
                if !d.is_null() { unsafe { *d = device }; }
                let req = write_c_str_out(buf, len, &comp);
                if len < req { VROverlayError_ArrayTooSmall } else { VROverlayError_None }
            }
            Err(e) => e,
        }
    }
    fn GetOverlayTransformOverlayRelative(state: &VrClientState, h: VROverlayHandle_t, p: *mut VROverlayHandle_t, m: *mut HmdMatrix34_t) -> EVROverlayError {
        match with_overlay(state, h, |ov| match &ov.transform {
            OverlayTransform::OverlayRelative { parent, matrix } => Ok((*parent, *matrix)),
            _ => Err(VROverlayError_WrongTransformType),
        }) {
            Ok((parent, matrix)) => {
                if !p.is_null() { unsafe { *p = parent }; }
                if !m.is_null() { unsafe { *m = matrix }; }
                VROverlayError_None
            }
            Err(e) => e,
        }
    }
    fn SetOverlayTransformOverlayRelative(state: &VrClientState, h: VROverlayHandle_t, parent: VROverlayHandle_t, m: *const HmdMatrix34_t) -> EVROverlayError {
        if m.is_null() {
            return VROverlayError_InvalidParameter;
        }
        // SAFETY: `m` checked non-null.
        let matrix = unsafe { *m };
        with_overlay_mut(state, h, true, |ov| {
            ov.transform = OverlayTransform::OverlayRelative { parent, matrix };
            VROverlayError_None
        })
    }
    fn SetOverlayTransformCursor(state: &VrClientState, h: VROverlayHandle_t, v: *const HmdVector2_t) -> EVROverlayError {
        if v.is_null() {
            return VROverlayError_InvalidParameter;
        }
        // SAFETY: `v` checked non-null.
        let hotspot = unsafe { *v };
        with_overlay_mut(state, h, false, |ov| {
            ov.transform = OverlayTransform::Cursor { hotspot };
            VROverlayError_None
        })
    }
    fn GetOverlayTransformCursor(state: &VrClientState, h: VROverlayHandle_t, v: *mut HmdVector2_t) -> EVROverlayError {
        if v.is_null() {
            return VROverlayError_InvalidParameter;
        }
        match with_overlay(state, h, |ov| match &ov.transform {
            OverlayTransform::Cursor { hotspot } => Ok(*hotspot),
            _ => Err(VROverlayError_WrongTransformType),
        }) {
            Ok(hotspot) => { unsafe { *v = hotspot }; VROverlayError_None }
            Err(e) => e,
        }
    }
    fn SetOverlayTransformProjection(_state: &VrClientState, h: VROverlayHandle_t, _o: ETrackingUniverseOrigin, _m: *const HmdMatrix34_t, _p: *const c_void, _e: EVREye) -> EVROverlayError {
        with_overlay(_state, h, |_| Ok(())).err().unwrap_or(VROverlayError_None)
    }
    fn SetSubviewPosition(state: &VrClientState, h: VROverlayHandle_t, x: f32, y: f32) -> EVROverlayError {
        with_overlay_mut(state, h, false, |ov| {
            ov.transform = OverlayTransform::Subview { x, y };
            VROverlayError_None
        })
    }
    fn ShowOverlay(state: &VrClientState, h: VROverlayHandle_t) -> EVROverlayError {
        with_overlay_mut(state, h, true, |ov| {
            ov.visible = true;
            VROverlayError_None
        })
    }
    fn HideOverlay(state: &VrClientState, h: VROverlayHandle_t) -> EVROverlayError {
        with_overlay_mut(state, h, true, |ov| {
            ov.visible = false;
            VROverlayError_None
        })
    }
    fn IsOverlayVisible(state: &VrClientState, h: VROverlayHandle_t) -> bool {
        with_overlay(state, h, |ov| Ok(ov.visible)).unwrap_or(false)
    }
    fn GetTransformForOverlayCoordinates(_state: &VrClientState, _h: VROverlayHandle_t, _o: ETrackingUniverseOrigin, _c: HmdVector2_t, m: *mut HmdMatrix34_t) -> EVROverlayError {
        if !m.is_null() {
            // SAFETY: writable `HmdMatrix34_t` output pointer.
            unsafe { *m = identity_matrix34() };
        }
        VROverlayError_None
    }
    fn WaitFrameSync(_state: &VrClientState, _ms: u32) -> EVROverlayError { VROverlayError_None }
    fn PollNextOverlayEvent(_state: &VrClientState, _h: VROverlayHandle_t, _e: *mut VREvent_t, _cb: u32) -> bool { false }
    fn GetOverlayInputMethod(state: &VrClientState, h: VROverlayHandle_t, m: *mut VROverlayInputMethod) -> EVROverlayError {
        if m.is_null() {
            return VROverlayError_InvalidParameter;
        }
        match with_overlay(state, h, |ov| Ok(ov.input_method)) {
            Ok(v) => { unsafe { *m = v }; VROverlayError_None }
            Err(e) => e,
        }
    }
    fn SetOverlayInputMethod(state: &VrClientState, h: VROverlayHandle_t, m: VROverlayInputMethod) -> EVROverlayError {
        with_overlay_mut(state, h, false, |ov| {
            ov.input_method = m;
            VROverlayError_None
        })
    }
    fn GetOverlayMouseScale(state: &VrClientState, h: VROverlayHandle_t, v: *mut HmdVector2_t) -> EVROverlayError {
        if v.is_null() {
            return VROverlayError_InvalidParameter;
        }
        match with_overlay(state, h, |ov| Ok(ov.mouse_scale)) {
            Ok(scale) => { unsafe { *v = scale }; VROverlayError_None }
            Err(e) => e,
        }
    }
    fn SetOverlayMouseScale(state: &VrClientState, h: VROverlayHandle_t, v: *const HmdVector2_t) -> EVROverlayError {
        if v.is_null() {
            return VROverlayError_InvalidParameter;
        }
        // SAFETY: `v` checked non-null.
        let scale = unsafe { *v };
        with_overlay_mut(state, h, false, |ov| {
            ov.mouse_scale = scale;
            VROverlayError_None
        })
    }
    fn ComputeOverlayIntersection(_state: &VrClientState, _h: VROverlayHandle_t, _p: *const c_void, _r: *mut c_void) -> bool { false }
    fn IsHoverTargetOverlay(_state: &VrClientState, _h: VROverlayHandle_t) -> bool { false }
    fn SetOverlayIntersectionMask(_state: &VrClientState, _h: VROverlayHandle_t, _m: *mut c_void, _n: u32, _s: u32) -> EVROverlayError { VROverlayError_None }
    fn TriggerLaserMouseHapticVibration(_state: &VrClientState, _h: VROverlayHandle_t, _d: f32, _f: f32, _a: f32) -> EVROverlayError { VROverlayError_None }
    fn SetOverlayCursor(_state: &VrClientState, _h: VROverlayHandle_t, _c: VROverlayHandle_t) -> EVROverlayError { VROverlayError_None }
    fn SetOverlayCursorPositionOverride(_state: &VrClientState, _h: VROverlayHandle_t, _c: *const HmdVector2_t) -> EVROverlayError { VROverlayError_None }
    fn ClearOverlayCursorPositionOverride(_state: &VrClientState, _h: VROverlayHandle_t) -> EVROverlayError { VROverlayError_None }
    fn SetOverlayTexture(state: &VrClientState, h: VROverlayHandle_t, t: *const Texture_t) -> EVROverlayError {
        if t.is_null() {
            return VROverlayError_InvalidTexture;
        }
        // SAFETY: caller passes valid `Texture_t` pointer.
        let tex = unsafe { &*t };
        state.set_overlay_texture(h, tex)
    }
    fn ClearOverlayTexture(state: &VrClientState, h: VROverlayHandle_t) -> EVROverlayError {
        state.clear_overlay_texture(h)
    }
    fn SetOverlayRaw(state: &VrClientState, h: VROverlayHandle_t, buf: *mut c_void, w: u32, ht: u32, bpp: u32) -> EVROverlayError {
        if buf.is_null() || w == 0 || ht == 0 || bpp != 4 {
            return VROverlayError_InvalidParameter;
        }
        let Some(len) = (w as usize).checked_mul(ht as usize).and_then(|n| n.checked_mul(4)) else {
            return VROverlayError_InvalidParameter;
        };
        if len as u64 > snail_local_ipc::MAX_RAW_UPLOAD_BYTES {
            return VROverlayError_InvalidParameter;
        }
        // SAFETY: caller provides `w * ht * 4` readable RGBA bytes when `SetOverlayRaw` is called.
        let rgba = unsafe { std::slice::from_raw_parts(buf.cast::<u8>(), len) };
        state.set_overlay_raw_rgba(h, w, ht, rgba)
    }
    fn SetOverlayFromFile(state: &VrClientState, h: VROverlayHandle_t, pchFilePath: *const c_char) -> EVROverlayError {
        // SAFETY: `pchFilePath` is NUL-terminated when non-null.
        let Some(path) = (unsafe { c_str_opt(pchFilePath) }) else {
            return VROverlayError_InvalidParameter;
        };
        state.set_overlay_from_file(h, std::path::Path::new(path))
    }
    fn GetOverlayTexture(state: &VrClientState, h: VROverlayHandle_t, _n: *mut *mut c_void, _r: *mut c_void, w: *mut u32, ht: *mut u32, _f: *mut u32, api: *mut ETextureType, cs: *mut EColorSpace, tb: *mut VRTextureBounds_t) -> EVROverlayError {
        match with_overlay(state, h, |ov| {
            Ok((ov.tex_width, ov.tex_height, ov.api_type, ov.color_space, ov.tex_bounds))
        }) {
            Ok((tw, th, api_t, cspace, bounds)) => {
                if !w.is_null() { unsafe { *w = tw }; }
                if !ht.is_null() { unsafe { *ht = th }; }
                if !api.is_null() { unsafe { *api = api_t }; }
                if !cs.is_null() { unsafe { *cs = cspace }; }
                if !tb.is_null() { unsafe { *tb = bounds }; }
                VROverlayError_None
            }
            Err(e) => e,
        }
    }
    fn ReleaseNativeOverlayHandle(_state: &VrClientState, _h: VROverlayHandle_t, _n: *mut c_void) -> EVROverlayError { VROverlayError_None }
    fn GetOverlayTextureSize(state: &VrClientState, h: VROverlayHandle_t, w: *mut u32, ht: *mut u32) -> EVROverlayError {
        match with_overlay(state, h, |ov| Ok((ov.tex_width, ov.tex_height))) {
            Ok((tw, th)) => {
                if !w.is_null() { unsafe { *w = tw }; }
                if !ht.is_null() { unsafe { *ht = th }; }
                VROverlayError_None
            }
            Err(e) => e,
        }
    }
    fn CreateDashboardOverlay(state: &VrClientState, pchOverlayKey: *const c_char, pchOverlayName: *const c_char, pMainHandle: *mut VROverlayHandle_t, pThumbHandle: *mut VROverlayHandle_t) -> EVROverlayError {
        // SAFETY: `pchOverlayKey` & `pchOverlayName` are NUL-terminated when non-null.
        let Some(key) = (unsafe { c_str_opt(pchOverlayKey) }) else {
            return VROverlayError_InvalidParameter;
        };
        // SAFETY: name pointer when non-null is NUL-terminated.
        let name = unsafe { c_str_opt(pchOverlayName) }.unwrap_or(key);
        let Ok(mut store) = state.overlays.lock() else {
            return VROverlayError_InvalidHandle;
        };
        let main_h = match store.create(K_INVALID_OVERLAY_HANDLE, key, name) {
            Ok(h) => h,
            Err(e) => return e,
        };
        let thumb_key = format!("{key}.thumb");
        let thumb_h = match store.create(main_h, &thumb_key, name) {
            Ok(h) => h,
            Err(e) => {
                let _ = store.destroy(main_h);
                return e;
            }
        };
        if !pMainHandle.is_null() { unsafe { *pMainHandle = main_h }; }
        if !pThumbHandle.is_null() { unsafe { *pThumbHandle = thumb_h }; }
        VROverlayError_None
    }
    fn IsDashboardVisible(_state: &VrClientState) -> bool { false }
    fn IsActiveDashboardOverlay(_state: &VrClientState, _h: VROverlayHandle_t) -> bool { false }
    fn SetDashboardOverlaySceneProcess(_state: &VrClientState, _h: VROverlayHandle_t, _pid: u32) -> EVROverlayError { VROverlayError_None }
    fn GetDashboardOverlaySceneProcess(_state: &VrClientState, _h: VROverlayHandle_t, pid: *mut u32) -> EVROverlayError {
        if !pid.is_null() { unsafe { *pid = std::process::id() }; }
        VROverlayError_None
    }
    fn ShowDashboard(_state: &VrClientState, _s: *const c_char) -> () {}
    fn GetPrimaryDashboardDevice(_state: &VrClientState) -> TrackedDeviceIndex_t { K_TRACKED_DEVICE_INDEX_HMD }
    fn ShowKeyboard(_state: &VrClientState, _im: i32, _lm: i32, _f: u32, _d: *const c_char, _m: u32, _t: *const c_char, _u: u64) -> EVROverlayError { VROverlayError_None }
    fn ShowKeyboardForOverlay(_state: &VrClientState, _h: VROverlayHandle_t, _im: i32, _lm: i32, _f: u32, _d: *const c_char, _m: u32, _t: *const c_char, _u: u64) -> EVROverlayError { VROverlayError_None }
    fn GetKeyboardText(_state: &VrClientState, buf: *mut c_char, len: u32) -> u32 {
        write_c_str_out(buf, len, "");
        0
    }
    fn HideKeyboard(_state: &VrClientState) -> () {}
    fn SetKeyboardTransformAbsolute(_state: &VrClientState, _o: ETrackingUniverseOrigin, _m: *const HmdMatrix34_t) -> () {}
    fn SetKeyboardPositionForOverlay(_state: &VrClientState, _h: VROverlayHandle_t, _r: HmdRect2_t) -> () {}
    fn ShowMessageOverlay(_state: &VrClientState, _t: *const c_char, _c: *const c_char, _b0: *const c_char, _b1: *const c_char, _b2: *const c_char, _b3: *const c_char) -> VRMessageOverlayResponse { 0 }
    fn CloseMessageOverlay(_state: &VrClientState) -> () {}

    // --- IVROverlayView ---
    fn AcquireOverlayView(state: &VrClientState, ulOverlayHandle: VROverlayHandle_t, _pNativeDevice: *mut VRNativeDevice_t, pOverlayView: *mut VROverlayView_t, unOverlayViewSize: u32) -> EVROverlayError {
        if pOverlayView.is_null() || unOverlayViewSize < std::mem::size_of::<VROverlayView_t>() as u32 {
            return VROverlayError_InvalidParameter;
        }
        let view = {
            let Ok(mut store) = state.overlays.lock() else {
                return VROverlayError_InvalidHandle;
            };
            let Ok(ov) = store.get_mut(ulOverlayHandle) else {
                return VROverlayError_InvalidHandle;
            };
            ov.view_ref_count = ov.view_ref_count.saturating_add(1);
            let mut v = VROverlayView_t {
                overlayHandle: ulOverlayHandle,
                texture: Texture_t {
                    handle: std::ptr::null_mut(),
                    eType: ov.api_type,
                    eColorSpace: ov.color_space,
                },
                textureBounds: ov.tex_bounds,
            };
            if let Some(vk_tex) = ov.native_vulkan {
                let raw = Box::into_raw(Box::new(vk_tex.to_abi()));
                if let Ok(mut allocs) = overlay_view_allocs().lock() {
                    allocs.insert(raw as usize, raw as usize);
                }
                v.texture.handle = raw.cast();
            }
            v
        };
        // SAFETY: caller verified `unOverlayViewSize >= size_of::<VROverlayView_t>()`.
        unsafe { *pOverlayView = view };
        VROverlayError_None
    }
    fn ReleaseOverlayView(state: &VrClientState, pOverlayView: *mut VROverlayView_t) -> EVROverlayError {
        if pOverlayView.is_null() {
            return VROverlayError_InvalidParameter;
        }
        // SAFETY: caller provides writable `VROverlayView_t`.
        let view = unsafe { *pOverlayView };
        if !view.texture.handle.is_null() && view.texture.eType == TextureType_Vulkan {
            let ptr_key = view.texture.handle as usize;
            let removed = overlay_view_allocs()
                .lock()
                .ok()
                .and_then(|mut g| g.remove(&ptr_key))
                .is_some();
            if removed {
                // SAFETY: allocated via `Box::into_raw` in `AcquireOverlayView` and tracked in `overlay_view_allocs`.
                unsafe { drop(Box::from_raw(view.texture.handle.cast::<VRVulkanTextureData_t>())) };
            }
        }
        if let Ok(mut store) = state.overlays.lock() {
            if let Ok(ov) = store.get_mut(view.overlayHandle) {
                ov.view_ref_count = ov.view_ref_count.saturating_sub(1);
            }
        }
        // SAFETY: zero released view struct cleanly.
        unsafe { *pOverlayView = VROverlayView_t::default() };
        VROverlayError_None
    }
    fn PostOverlayEvent(_state: &VrClientState, _ulOverlayHandle: VROverlayHandle_t, _pvrEvent: *const VREvent_t) -> () {}
    fn IsViewingPermitted(state: &VrClientState, ulOverlayHandle: VROverlayHandle_t) -> bool {
        with_overlay(state, ulOverlayHandle, |_| Ok(true)).unwrap_or(false)
    }

    // --- IVRRenderModels ---
    fn LoadRenderModel_Async(_state: &VrClientState, pchRenderModelName: *const c_char, ppRenderModel: *mut *mut RenderModel_t) -> EVRRenderModelError {
        if ppRenderModel.is_null() {
            return VRRenderModelError_InvalidArg;
        }
        // SAFETY: `pchRenderModelName` is a NUL-terminated caller pointer when non-null.
        let name = unsafe { c_str_opt(pchRenderModelName) };
        let (owned, vertices, indices, texture_id) = if name == Some(HMD_MODEL_NAME) {
            let (verts, indices) = build_box_mesh(HMD_HALF_EXTENTS);
            let (v, i) = (verts.as_ptr(), indices.as_ptr());
            let (nv, ni) = (verts.len(), indices.len());
            let owned = OwnedRenderModel {
                _vertices: verts,
                _indices: indices,
            };
            (owned, (v, nv), (i, ni), HMD_TEXTURE_ID)
        } else if let Some(r) = name.and_then(render_models::resolve_controller_model) {
            let (verts, indices) = match r.component {
                Some(comp) => (&comp.vertices[..], &comp.indices[..]),
                None => (&r.model.combined_vertices[..], &r.model.combined_indices[..]),
            };
            (
                OwnedRenderModel::default(),
                (verts.as_ptr(), verts.len()),
                (indices.as_ptr(), indices.len()),
                render_models::texture_id(r.side),
            )
        } else {
            // SAFETY: caller validated `ppRenderModel` non-null above.
            unsafe { *ppRenderModel = std::ptr::null_mut() };
            return VRRenderModelError_InvalidArg;
        };
        if std::env::var_os("SNAILXR_LOG").is_some_and(|v| v != "0") {
            static LOG_CNT: AtomicU32 = AtomicU32::new(0);
            if LOG_CNT.fetch_add(1, Ordering::Relaxed) < 24 {
                eprintln!(
                    "[snail-vrclient] LoadRenderModel_Async name={name:?} verts={} tris={} tex={texture_id}",
                    vertices.1,
                    indices.1 / 3
                );
            }
        }
        let model = Box::new(RenderModel_t {
            rVertexData: vertices.0,
            unVertexCount: vertices.1 as u32,
            rIndexData: indices.0,
            unTriangleCount: (indices.1 / 3) as u32,
            diffuseTextureId: texture_id,
        });
        let raw = Box::into_raw(model);
        if let Ok(mut guard) = render_model_allocs().lock() {
            guard.insert(raw as usize, owned);
        }
        // SAFETY: caller validated `ppRenderModel` non-null above.
        unsafe { *ppRenderModel = raw };
        VRRenderModelError_None
    }
    fn FreeRenderModel(_state: &VrClientState, pRenderModel: *mut RenderModel_t) -> () {
        if pRenderModel.is_null() {
            return;
        }
        let owned = render_model_allocs()
            .lock()
            .ok()
            .and_then(|mut g| g.remove(&(pRenderModel as usize)));
        if let Some(backing) = owned {
            // SAFETY: `pRenderModel` was allocated via `Box::into_raw` and tracked in `render_model_allocs`.
            unsafe { drop(Box::from_raw(pRenderModel)) };
            drop(backing);
        }
    }
    fn LoadTexture_Async(_state: &VrClientState, textureId: TextureID_t, ppTexture: *mut *mut RenderModel_TextureMap_t) -> EVRRenderModelError {
        if ppTexture.is_null() {
            return VRRenderModelError_InvalidArg;
        }
        if std::env::var_os("SNAILXR_LOG").is_some_and(|v| v != "0") {
            static LOG_CNT: AtomicU32 = AtomicU32::new(0);
            if LOG_CNT.fetch_add(1, Ordering::Relaxed) < 12 {
                eprintln!("[snail-vrclient] LoadTexture_Async textureId={textureId}");
            }
        }
        let controller = render_models::side_for_texture_id(textureId).and_then(render_models::touch_plus);
        let (owned, width, height, data) = if textureId == HMD_TEXTURE_ID {
            let texels = build_hmd_rgba_texture(HMD_TEXTURE_SIZE, HMD_TEXTURE_SIZE);
            let data = texels.as_ptr();
            (
                OwnedTextureMap { _texels: texels },
                HMD_TEXTURE_SIZE,
                HMD_TEXTURE_SIZE,
                data,
            )
        } else if let Some(model) = controller {
            (
                OwnedTextureMap::default(),
                model.tex_width,
                model.tex_height,
                model.texels.as_ptr(),
            )
        } else {
            // SAFETY: caller validated `ppTexture` non-null above.
            unsafe { *ppTexture = std::ptr::null_mut() };
            return VRRenderModelError_InvalidArg;
        };
        let tex = Box::new(RenderModel_TextureMap_t {
            unWidth: width,
            unHeight: height,
            rubTextureMapData: data,
            format: 0,
            unMipLevels: 1,
        });
        let raw = Box::into_raw(tex);
        if let Ok(mut guard) = texture_map_allocs().lock() {
            guard.insert(raw as usize, owned);
        }
        // SAFETY: caller validated `ppTexture` non-null above.
        unsafe { *ppTexture = raw };
        VRRenderModelError_None
    }
    fn FreeTexture(_state: &VrClientState, pTexture: *mut RenderModel_TextureMap_t) -> () {
        if pTexture.is_null() {
            return;
        }
        let owned = texture_map_allocs()
            .lock()
            .ok()
            .and_then(|mut g| g.remove(&(pTexture as usize)));
        if let Some(backing) = owned {
            // SAFETY: `pTexture` was allocated via `Box::into_raw` and tracked in `texture_map_allocs`.
            unsafe { drop(Box::from_raw(pTexture)) };
            drop(backing);
        }
    }
    fn LoadTextureD3D11_Async(_state: &VrClientState, id: TextureID_t, _dev: *mut c_void, pp: *mut *mut c_void) -> EVRRenderModelError {
        if std::env::var_os("SNAILXR_LOG").is_some_and(|v| v != "0") {
            static LOG_CNT: AtomicU32 = AtomicU32::new(0);
            if LOG_CNT.fetch_add(1, Ordering::Relaxed) < 8 {
                eprintln!("[snail-vrclient] LoadTextureD3D11_Async id={id} (unsupported -> InvalidArg)");
            }
        }
        if !pp.is_null() { unsafe { *pp = std::ptr::null_mut() }; }
        VRRenderModelError_InvalidArg
    }
    fn LoadIntoTextureD3D11_Async(_state: &VrClientState, _id: TextureID_t, _dst: *mut c_void) -> EVRRenderModelError {
        VRRenderModelError_InvalidArg
    }
    fn FreeTextureD3D11(_state: &VrClientState, _tex: *mut c_void) -> () {}
    fn GetRenderModelName(_state: &VrClientState, idx: u32, buf: *mut c_char, len: u32) -> u32 {
        match idx {
            0 => write_c_str_out(buf, len, HMD_MODEL_NAME),
            1 => write_c_str_out(buf, len, "oculus_quest2_controller_left"),
            2 => write_c_str_out(buf, len, "oculus_quest2_controller_right"),
            _ => 0,
        }
    }
    fn GetRenderModelCount(_state: &VrClientState) -> u32 { 3 }
    fn GetComponentCount(_state: &VrClientState, pchRenderModelName: *const c_char) -> u32 {
        // SAFETY: `pchRenderModelName` is a NUL-terminated caller string when non-null.
        let Some(name) = (unsafe { c_str_opt(pchRenderModelName) }) else {
            return 0;
        };
        if name == HMD_MODEL_NAME {
            return 1;
        }
        match render_models::resolve_controller_model(name) {
            Some(r) if r.component.is_none() => r.model.components.len() as u32,
            _ => 0,
        }
    }
    fn GetComponentName(_state: &VrClientState, pchRenderModelName: *const c_char, idx: u32, buf: *mut c_char, len: u32) -> u32 {
        // SAFETY: `pchRenderModelName` is a NUL-terminated caller string when non-null.
        let comp = unsafe { c_str_opt(pchRenderModelName) }.and_then(|name| {
            if name == HMD_MODEL_NAME {
                return (idx == 0).then_some("body");
            }
            let r = render_models::resolve_controller_model(name)?;
            if r.component.is_some() {
                return None;
            }
            r.model.components.get(idx as usize).map(|c| c.name.as_str())
        });
        if let Some(comp) = comp {
            write_c_str_out(buf, len, comp)
        } else {
            write_c_str_out(buf, len, "");
            0
        }
    }
    fn GetComponentButtonMask(_state: &VrClientState, pchRenderModelName: *const c_char, pchComponentName: *const c_char) -> u64 {
        // SAFETY: caller string pointers when non-null are NUL-terminated.
        let (Some(name), Some(comp)) = (unsafe { c_str_opt(pchRenderModelName) }, unsafe { c_str_opt(pchComponentName) }) else {
            return 0;
        };
        match render_models::controller_component(name, comp) {
            Some((_, comp)) => render_models::component_button_mask(&comp.name),
            None => 0,
        }
    }
    fn GetComponentRenderModelName(_state: &VrClientState, pchRenderModelName: *const c_char, pchComponentName: *const c_char, buf: *mut c_char, len: u32) -> u32 {
        // SAFETY: caller string pointers when non-null are NUL-terminated.
        let (Some(name), Some(comp)) = (unsafe { c_str_opt(pchRenderModelName) }, unsafe { c_str_opt(pchComponentName) }) else {
            write_c_str_out(buf, len, "");
            return 0;
        };
        if name == HMD_MODEL_NAME && comp == "body" {
            write_c_str_out(buf, len, HMD_MODEL_NAME)
        } else if render_models::controller_component(name, comp).is_some() {
            // Each component is its own render model, e.g. `oculus_quest2_controller_left_trigger`.
            write_c_str_out(buf, len, &format!("{name}_{comp}"))
        } else {
            write_c_str_out(buf, len, "");
            0
        }
    }
    fn GetComponentStateForDevicePath(state: &VrClientState, pchRenderModelName: *const c_char, pchComponentName: *const c_char, devicePath: VRInputValueHandle_t, _ms: *const RenderModel_ControllerMode_State_t, pComponentState: *mut RenderModel_ComponentState_t) -> bool {
        if pComponentState.is_null() {
            return false;
        }
        // SAFETY: caller string pointers when non-null are NUL-terminated.
        let (Some(name), Some(comp)) = (unsafe { c_str_opt(pchRenderModelName) }, unsafe { c_str_opt(pchComponentName) }) else {
            return false;
        };
        let out = if name == HMD_MODEL_NAME && comp == "body" {
            static_component_state()
        } else if let Some((model_side, comp)) = render_models::controller_component(name, comp) {
            let side = state
                .input
                .lock()
                .ok()
                .and_then(|reg| reg.side_for_device_handle(devicePath))
                .unwrap_or(model_side);
            let (_, ctrls, _) = state.snapshot_poses(TrackingUniverseStanding);
            let ctrl = match side {
                HandSide::Left => &ctrls[0],
                HandSide::Right => &ctrls[1],
            };
            controller_component_state(comp, &render_models::ControllerInput::from_touch_plus(ctrl))
        } else {
            return false;
        };
        // SAFETY: caller verified `pComponentState` non-null writable output.
        unsafe { *pComponentState = out };
        true
    }
    fn GetComponentState(_state: &VrClientState, pchRenderModelName: *const c_char, pchComponentName: *const c_char, pControllerState: *const VRControllerState001_t, _ms: *const RenderModel_ControllerMode_State_t, pComponentState: *mut RenderModel_ComponentState_t) -> bool {
        if pComponentState.is_null() {
            return false;
        }
        // SAFETY: caller string pointers when non-null are NUL-terminated.
        let (Some(name), Some(comp)) = (unsafe { c_str_opt(pchRenderModelName) }, unsafe { c_str_opt(pchComponentName) }) else {
            return false;
        };
        let out = if name == HMD_MODEL_NAME && comp == "body" {
            static_component_state()
        } else if let Some((_, comp)) = render_models::controller_component(name, comp) {
            let input = if pControllerState.is_null() {
                render_models::ControllerInput::default()
            } else {
                // SAFETY: caller provides readable `VRControllerState001_t` when non-null.
                render_models::ControllerInput::from_legacy(unsafe { &*pControllerState })
            };
            controller_component_state(comp, &input)
        } else {
            return false;
        };
        // SAFETY: caller verified `pComponentState` non-null writable output.
        unsafe { *pComponentState = out };
        true
    }
    fn RenderModelHasComponent(_state: &VrClientState, pchRenderModelName: *const c_char, pchComponentName: *const c_char) -> bool {
        // SAFETY: caller string pointers when non-null are NUL-terminated.
        let (Some(name), Some(comp)) = (unsafe { c_str_opt(pchRenderModelName) }, unsafe { c_str_opt(pchComponentName) }) else {
            return false;
        };
        (name == HMD_MODEL_NAME && comp == "body")
            || render_models::controller_component(name, comp).is_some()
    }
    fn GetRenderModelThumbnailURL(_state: &VrClientState, _n: *const c_char, buf: *mut c_char, len: u32, pe: *mut EVRRenderModelError) -> u32 {
        if !pe.is_null() { unsafe { *pe = VRRenderModelError_None }; }
        write_c_str_out(buf, len, "")
    }
    fn GetRenderModelOriginalPath(_state: &VrClientState, _n: *const c_char, buf: *mut c_char, len: u32, pe: *mut EVRRenderModelError) -> u32 {
        if !pe.is_null() { unsafe { *pe = VRRenderModelError_None }; }
        write_c_str_out(buf, len, "")
    }
    fn GetRenderModelErrorNameFromEnum(_state: &VrClientState, e: EVRRenderModelError) -> *const c_char {
        if e == VRRenderModelError_None { c"VRRenderModelError_None".as_ptr() } else { c"VRRenderModelError_InvalidArg".as_ptr() }
    }

    // --- IVRExtendedDisplay ---
    fn GetWindowBounds(state: &VrClientState, pnX: *mut i32, pnY: *mut i32, pnWidth: *mut u32, pnHeight: *mut u32) -> () {
        let (w, h) = state.feedback.recommended_eye_size();
        if !pnX.is_null() { unsafe { *pnX = 0 }; }
        if !pnY.is_null() { unsafe { *pnY = 0 }; }
        if !pnWidth.is_null() { unsafe { *pnWidth = w.saturating_mul(2) }; }
        if !pnHeight.is_null() { unsafe { *pnHeight = h }; }
    }
    fn GetEyeOutputViewport(state: &VrClientState, eEye: EVREye, pnX: *mut u32, pnY: *mut u32, pnWidth: *mut u32, pnHeight: *mut u32) -> () {
        let (w, h) = state.feedback.recommended_eye_size();
        if !pnX.is_null() { unsafe { *pnX = if eEye == Eye_Right { w } else { 0 } }; }
        if !pnY.is_null() { unsafe { *pnY = 0 }; }
        if !pnWidth.is_null() { unsafe { *pnWidth = w }; }
        if !pnHeight.is_null() { unsafe { *pnHeight = h }; }
    }
    fn GetDXGIOutputInfo(_state: &VrClientState, pnAdapterIndex: *mut i32, pnAdapterOutputIndex: *mut i32) -> () {
        if !pnAdapterIndex.is_null() { unsafe { *pnAdapterIndex = -1 }; }
        if !pnAdapterOutputIndex.is_null() { unsafe { *pnAdapterOutputIndex = -1 }; }
    }

    // --- IVRScreenshots ---
    // No screenshot pipeline: hooks are accepted so the application keeps its
    // own capture path, requests fail cleanly and queries find no handle.
    fn RequestScreenshot(_state: &VrClientState, pOutScreenshotHandle: *mut ScreenshotHandle_t, _type: EVRScreenshotType, _pchPreviewFilename: *const c_char, _pchVRFilename: *const c_char) -> EVRScreenshotError {
        if !pOutScreenshotHandle.is_null() { unsafe { *pOutScreenshotHandle = k_unScreenshotHandleInvalid }; }
        VRScreenshotError_RequestFailed
    }
    fn HookScreenshot(_state: &VrClientState, _pSupportedTypes: *const EVRScreenshotType, _numTypes: i32) -> EVRScreenshotError {
        VRScreenshotError_None
    }
    fn GetScreenshotPropertyType(_state: &VrClientState, _screenshotHandle: ScreenshotHandle_t, pError: *mut EVRScreenshotError) -> EVRScreenshotType {
        if !pError.is_null() { unsafe { *pError = VRScreenshotError_NotFound }; }
        VRScreenshotType_None
    }
    fn GetScreenshotPropertyFilename(_state: &VrClientState, _screenshotHandle: ScreenshotHandle_t, _filenameType: EVRScreenshotPropertyFilenames, pchFilename: *mut c_char, cchFilename: u32, pError: *mut EVRScreenshotError) -> u32 {
        if !pError.is_null() { unsafe { *pError = VRScreenshotError_NotFound }; }
        if !pchFilename.is_null() && cchFilename > 0 { unsafe { *pchFilename = 0 }; }
        0
    }
    fn UpdateScreenshotProgress(_state: &VrClientState, _screenshotHandle: ScreenshotHandle_t, _flProgress: f32) -> EVRScreenshotError {
        VRScreenshotError_None
    }
    fn TakeStereoScreenshot(_state: &VrClientState, pOutScreenshotHandle: *mut ScreenshotHandle_t, _pchPreviewFilename: *const c_char, _pchVRFilename: *const c_char) -> EVRScreenshotError {
        if !pOutScreenshotHandle.is_null() { unsafe { *pOutScreenshotHandle = k_unScreenshotHandleInvalid }; }
        VRScreenshotError_RequestFailed
    }
    fn SubmitScreenshot(_state: &VrClientState, _screenshotHandle: ScreenshotHandle_t, _type: EVRScreenshotType, _pchSourcePreviewFilename: *const c_char, _pchSourceVRFilename: *const c_char) -> EVRScreenshotError {
        VRScreenshotError_NotFound
    }
}

// IVRSettings_002 (includes Sync at slot 1) & IVRSettings_003
def_dual_vtables!(
    SettingsVTable002, SettingsFnTable002,
    [
        GetSettingsErrorNameFromEnum: fn(EVRSettingsError) -> *const c_char,
        Sync: fn(bool, *mut EVRSettingsError) -> bool,
        SetBool: fn(*const c_char, *const c_char, bool, *mut EVRSettingsError) -> (),
        SetInt32: fn(*const c_char, *const c_char, i32, *mut EVRSettingsError) -> (),
        SetFloat: fn(*const c_char, *const c_char, f32, *mut EVRSettingsError) -> (),
        SetString: fn(*const c_char, *const c_char, *const c_char, *mut EVRSettingsError) -> (),
        GetBool: fn(*const c_char, *const c_char, *mut EVRSettingsError) -> bool,
        GetInt32: fn(*const c_char, *const c_char, *mut EVRSettingsError) -> i32,
        GetFloat: fn(*const c_char, *const c_char, *mut EVRSettingsError) -> f32,
        GetString: fn(*const c_char, *const c_char, *mut c_char, u32, *mut EVRSettingsError) -> (),
        RemoveSection: fn(*const c_char, *mut EVRSettingsError) -> (),
        RemoveKeyInSection: fn(*const c_char, *const c_char, *mut EVRSettingsError) -> (),
    ]
);
def_dual_vtables!(
    SettingsVTable003, SettingsFnTable003,
    [
        GetSettingsErrorNameFromEnum: fn(EVRSettingsError) -> *const c_char,
        SetBool: fn(*const c_char, *const c_char, bool, *mut EVRSettingsError) -> (),
        SetInt32: fn(*const c_char, *const c_char, i32, *mut EVRSettingsError) -> (),
        SetFloat: fn(*const c_char, *const c_char, f32, *mut EVRSettingsError) -> (),
        SetString: fn(*const c_char, *const c_char, *const c_char, *mut EVRSettingsError) -> (),
        GetBool: fn(*const c_char, *const c_char, *mut EVRSettingsError) -> bool,
        GetInt32: fn(*const c_char, *const c_char, *mut EVRSettingsError) -> i32,
        GetFloat: fn(*const c_char, *const c_char, *mut EVRSettingsError) -> f32,
        GetString: fn(*const c_char, *const c_char, *mut c_char, u32, *mut EVRSettingsError) -> (),
        RemoveSection: fn(*const c_char, *mut EVRSettingsError) -> (),
        RemoveKeyInSection: fn(*const c_char, *const c_char, *mut EVRSettingsError) -> (),
    ]
);

// IVRChaperone_003 (8 methods) & 004 (adds ResetZeroPose)
def_dual_vtables!(
    ChaperoneVTable003, ChaperoneFnTable003,
    [
        GetCalibrationState: fn() -> ChaperoneCalibrationState,
        GetPlayAreaSize: fn(*mut f32, *mut f32) -> bool,
        GetPlayAreaRect: fn(*mut HmdQuad_t) -> bool,
        ReloadInfo: fn() -> (),
        SetSceneColor: fn(HmdColor_t) -> (),
        GetBoundsColor: fn(*mut HmdColor_t, i32, f32, *mut HmdColor_t) -> (),
        AreBoundsVisible: fn() -> bool,
        ForceBoundsVisible: fn(bool) -> (),
    ]
);
def_dual_vtables!(
    ChaperoneVTable004, ChaperoneFnTable004,
    [
        GetCalibrationState: fn() -> ChaperoneCalibrationState,
        GetPlayAreaSize: fn(*mut f32, *mut f32) -> bool,
        GetPlayAreaRect: fn(*mut HmdQuad_t) -> bool,
        ReloadInfo: fn() -> (),
        SetSceneColor: fn(HmdColor_t) -> (),
        GetBoundsColor: fn(*mut HmdColor_t, i32, f32, *mut HmdColor_t) -> (),
        AreBoundsVisible: fn() -> bool,
        ForceBoundsVisible: fn(bool) -> (),
        ResetZeroPose: fn(ETrackingUniverseOrigin) -> (),
    ]
);

// IVRApplications_007 (30 methods) & 008 (31 methods, RegisterSubprocess at 29)
def_dual_vtables!(
    AppsVTable007, AppsFnTable007,
    [
        AddApplicationManifest: fn(*const c_char, bool) -> EVRApplicationError,
        RemoveApplicationManifest: fn(*const c_char) -> EVRApplicationError,
        IsApplicationInstalled: fn(*const c_char) -> bool,
        GetApplicationCount: fn() -> u32,
        GetApplicationKeyByIndex: fn(u32, *mut c_char, u32) -> EVRApplicationError,
        GetApplicationKeyByProcessId: fn(u32, *mut c_char, u32) -> EVRApplicationError,
        LaunchApplication: fn(*const c_char) -> EVRApplicationError,
        LaunchTemplateApplication: fn(*const c_char, *const c_char, *const c_void, u32) -> EVRApplicationError,
        LaunchApplicationFromMimeType: fn(*const c_char, *const c_char) -> EVRApplicationError,
        LaunchDashboardOverlay: fn(*const c_char) -> EVRApplicationError,
        CancelApplicationLaunch: fn(*const c_char) -> bool,
        IdentifyApplication: fn(u32, *const c_char) -> EVRApplicationError,
        GetApplicationProcessId: fn(*const c_char) -> u32,
        GetApplicationsErrorNameFromEnum: fn(EVRApplicationError) -> *const c_char,
        GetApplicationPropertyString: fn(*const c_char, EVRApplicationProperty, *mut c_char, u32, *mut EVRApplicationError) -> u32,
        GetApplicationPropertyBool: fn(*const c_char, EVRApplicationProperty, *mut EVRApplicationError) -> bool,
        GetApplicationPropertyUint64: fn(*const c_char, EVRApplicationProperty, *mut EVRApplicationError) -> u64,
        SetApplicationAutoLaunch: fn(*const c_char, bool) -> EVRApplicationError,
        GetApplicationAutoLaunch: fn(*const c_char) -> bool,
        SetDefaultApplicationForMimeType: fn(*const c_char, *const c_char) -> EVRApplicationError,
        GetDefaultApplicationForMimeType: fn(*const c_char, *mut c_char, u32) -> bool,
        GetApplicationSupportedMimeTypes: fn(*const c_char, *mut c_char, u32) -> bool,
        GetApplicationsThatSupportMimeType: fn(*const c_char, *mut c_char, u32) -> u32,
        GetApplicationLaunchArguments: fn(u32, *mut c_char, u32) -> u32,
        GetStartingApplication: fn(*mut c_char, u32) -> EVRApplicationError,
        GetSceneApplicationState: fn() -> EVRSceneApplicationState,
        PerformApplicationPrelaunchCheck: fn(*const c_char) -> EVRApplicationError,
        GetSceneApplicationStateNameFromEnum: fn(EVRSceneApplicationState) -> *const c_char,
        LaunchInternalProcess: fn(*const c_char, *const c_char, *const c_char) -> EVRApplicationError,
        GetCurrentSceneProcessId: fn() -> u32,
    ]
);
def_dual_vtables!(
    AppsVTable008, AppsFnTable008,
    [
        AddApplicationManifest: fn(*const c_char, bool) -> EVRApplicationError,
        RemoveApplicationManifest: fn(*const c_char) -> EVRApplicationError,
        IsApplicationInstalled: fn(*const c_char) -> bool,
        GetApplicationCount: fn() -> u32,
        GetApplicationKeyByIndex: fn(u32, *mut c_char, u32) -> EVRApplicationError,
        GetApplicationKeyByProcessId: fn(u32, *mut c_char, u32) -> EVRApplicationError,
        LaunchApplication: fn(*const c_char) -> EVRApplicationError,
        LaunchTemplateApplication: fn(*const c_char, *const c_char, *const c_void, u32) -> EVRApplicationError,
        LaunchApplicationFromMimeType: fn(*const c_char, *const c_char) -> EVRApplicationError,
        LaunchDashboardOverlay: fn(*const c_char) -> EVRApplicationError,
        CancelApplicationLaunch: fn(*const c_char) -> bool,
        IdentifyApplication: fn(u32, *const c_char) -> EVRApplicationError,
        GetApplicationProcessId: fn(*const c_char) -> u32,
        GetApplicationsErrorNameFromEnum: fn(EVRApplicationError) -> *const c_char,
        GetApplicationPropertyString: fn(*const c_char, EVRApplicationProperty, *mut c_char, u32, *mut EVRApplicationError) -> u32,
        GetApplicationPropertyBool: fn(*const c_char, EVRApplicationProperty, *mut EVRApplicationError) -> bool,
        GetApplicationPropertyUint64: fn(*const c_char, EVRApplicationProperty, *mut EVRApplicationError) -> u64,
        SetApplicationAutoLaunch: fn(*const c_char, bool) -> EVRApplicationError,
        GetApplicationAutoLaunch: fn(*const c_char) -> bool,
        SetDefaultApplicationForMimeType: fn(*const c_char, *const c_char) -> EVRApplicationError,
        GetDefaultApplicationForMimeType: fn(*const c_char, *mut c_char, u32) -> bool,
        GetApplicationSupportedMimeTypes: fn(*const c_char, *mut c_char, u32) -> bool,
        GetApplicationsThatSupportMimeType: fn(*const c_char, *mut c_char, u32) -> u32,
        GetApplicationLaunchArguments: fn(u32, *mut c_char, u32) -> u32,
        GetStartingApplication: fn(*mut c_char, u32) -> EVRApplicationError,
        GetSceneApplicationState: fn() -> EVRSceneApplicationState,
        PerformApplicationPrelaunchCheck: fn(*const c_char) -> EVRApplicationError,
        GetSceneApplicationStateNameFromEnum: fn(EVRSceneApplicationState) -> *const c_char,
        LaunchInternalProcess: fn(*const c_char, *const c_char, *const c_char) -> EVRApplicationError,
        RegisterSubprocess: fn(u32) -> EVRApplicationError,
        GetCurrentSceneProcessId: fn() -> u32,
    ]
);

// IVROverlay_024/025 (78), 026 (82), 027 (80), 028 (82)
def_dual_vtables!(
    OverlayVTable025, OverlayFnTable025,
    [
        FindOverlay: fn(*const c_char, *mut VROverlayHandle_t) -> EVROverlayError,
        CreateOverlay: fn(*const c_char, *const c_char, *mut VROverlayHandle_t) -> EVROverlayError,
        DestroyOverlay: fn(VROverlayHandle_t) -> EVROverlayError,
        GetOverlayKey: fn(VROverlayHandle_t, *mut c_char, u32, *mut EVROverlayError) -> u32,
        GetOverlayName: fn(VROverlayHandle_t, *mut c_char, u32, *mut EVROverlayError) -> u32,
        SetOverlayName: fn(VROverlayHandle_t, *const c_char) -> EVROverlayError,
        GetOverlayImageData: fn(VROverlayHandle_t, *mut c_void, u32, *mut u32, *mut u32) -> EVROverlayError,
        GetOverlayErrorNameFromEnum: fn(EVROverlayError) -> *const c_char,
        SetOverlayRenderingPid: fn(VROverlayHandle_t, u32) -> EVROverlayError,
        GetOverlayRenderingPid: fn(VROverlayHandle_t) -> u32,
        SetOverlayFlag: fn(VROverlayHandle_t, VROverlayFlags, bool) -> EVROverlayError,
        GetOverlayFlag: fn(VROverlayHandle_t, VROverlayFlags, *mut bool) -> EVROverlayError,
        GetOverlayFlags: fn(VROverlayHandle_t, *mut u32) -> EVROverlayError,
        SetOverlayColor: fn(VROverlayHandle_t, f32, f32, f32) -> EVROverlayError,
        GetOverlayColor: fn(VROverlayHandle_t, *mut f32, *mut f32, *mut f32) -> EVROverlayError,
        SetOverlayAlpha: fn(VROverlayHandle_t, f32) -> EVROverlayError,
        GetOverlayAlpha: fn(VROverlayHandle_t, *mut f32) -> EVROverlayError,
        SetOverlayTexelAspect: fn(VROverlayHandle_t, f32) -> EVROverlayError,
        GetOverlayTexelAspect: fn(VROverlayHandle_t, *mut f32) -> EVROverlayError,
        SetOverlaySortOrder: fn(VROverlayHandle_t, u32) -> EVROverlayError,
        GetOverlaySortOrder: fn(VROverlayHandle_t, *mut u32) -> EVROverlayError,
        SetOverlayWidthInMeters: fn(VROverlayHandle_t, f32) -> EVROverlayError,
        GetOverlayWidthInMeters: fn(VROverlayHandle_t, *mut f32) -> EVROverlayError,
        SetOverlayCurvature: fn(VROverlayHandle_t, f32) -> EVROverlayError,
        GetOverlayCurvature: fn(VROverlayHandle_t, *mut f32) -> EVROverlayError,
        SetOverlayTextureColorSpace: fn(VROverlayHandle_t, EColorSpace) -> EVROverlayError,
        GetOverlayTextureColorSpace: fn(VROverlayHandle_t, *mut EColorSpace) -> EVROverlayError,
        SetOverlayTextureBounds: fn(VROverlayHandle_t, *const VRTextureBounds_t) -> EVROverlayError,
        GetOverlayTextureBounds: fn(VROverlayHandle_t, *mut VRTextureBounds_t) -> EVROverlayError,
        GetOverlayTransformType: fn(VROverlayHandle_t, *mut VROverlayTransformType) -> EVROverlayError,
        SetOverlayTransformAbsolute: fn(VROverlayHandle_t, ETrackingUniverseOrigin, *const HmdMatrix34_t) -> EVROverlayError,
        GetOverlayTransformAbsolute: fn(VROverlayHandle_t, *mut ETrackingUniverseOrigin, *mut HmdMatrix34_t) -> EVROverlayError,
        SetOverlayTransformTrackedDeviceRelative: fn(VROverlayHandle_t, TrackedDeviceIndex_t, *const HmdMatrix34_t) -> EVROverlayError,
        GetOverlayTransformTrackedDeviceRelative: fn(VROverlayHandle_t, *mut TrackedDeviceIndex_t, *mut HmdMatrix34_t) -> EVROverlayError,
        SetOverlayTransformTrackedDeviceComponent: fn(VROverlayHandle_t, TrackedDeviceIndex_t, *const c_char) -> EVROverlayError,
        GetOverlayTransformTrackedDeviceComponent: fn(VROverlayHandle_t, *mut TrackedDeviceIndex_t, *mut c_char, u32) -> EVROverlayError,
        GetOverlayTransformOverlayRelative: fn(VROverlayHandle_t, *mut VROverlayHandle_t, *mut HmdMatrix34_t) -> EVROverlayError,
        SetOverlayTransformOverlayRelative: fn(VROverlayHandle_t, VROverlayHandle_t, *const HmdMatrix34_t) -> EVROverlayError,
        SetOverlayTransformCursor: fn(VROverlayHandle_t, *const HmdVector2_t) -> EVROverlayError,
        GetOverlayTransformCursor: fn(VROverlayHandle_t, *mut HmdVector2_t) -> EVROverlayError,
        ShowOverlay: fn(VROverlayHandle_t) -> EVROverlayError,
        HideOverlay: fn(VROverlayHandle_t) -> EVROverlayError,
        IsOverlayVisible: fn(VROverlayHandle_t) -> bool,
        GetTransformForOverlayCoordinates: fn(VROverlayHandle_t, ETrackingUniverseOrigin, HmdVector2_t, *mut HmdMatrix34_t) -> EVROverlayError,
        PollNextOverlayEvent: fn(VROverlayHandle_t, *mut VREvent_t, u32) -> bool,
        GetOverlayInputMethod: fn(VROverlayHandle_t, *mut VROverlayInputMethod) -> EVROverlayError,
        SetOverlayInputMethod: fn(VROverlayHandle_t, VROverlayInputMethod) -> EVROverlayError,
        GetOverlayMouseScale: fn(VROverlayHandle_t, *mut HmdVector2_t) -> EVROverlayError,
        SetOverlayMouseScale: fn(VROverlayHandle_t, *const HmdVector2_t) -> EVROverlayError,
        ComputeOverlayIntersection: fn(VROverlayHandle_t, *const c_void, *mut c_void) -> bool,
        IsHoverTargetOverlay: fn(VROverlayHandle_t) -> bool,
        SetOverlayIntersectionMask: fn(VROverlayHandle_t, *mut c_void, u32, u32) -> EVROverlayError,
        TriggerLaserMouseHapticVibration: fn(VROverlayHandle_t, f32, f32, f32) -> EVROverlayError,
        SetOverlayCursor: fn(VROverlayHandle_t, VROverlayHandle_t) -> EVROverlayError,
        SetOverlayCursorPositionOverride: fn(VROverlayHandle_t, *const HmdVector2_t) -> EVROverlayError,
        ClearOverlayCursorPositionOverride: fn(VROverlayHandle_t) -> EVROverlayError,
        SetOverlayTexture: fn(VROverlayHandle_t, *const Texture_t) -> EVROverlayError,
        ClearOverlayTexture: fn(VROverlayHandle_t) -> EVROverlayError,
        SetOverlayRaw: fn(VROverlayHandle_t, *mut c_void, u32, u32, u32) -> EVROverlayError,
        SetOverlayFromFile: fn(VROverlayHandle_t, *const c_char) -> EVROverlayError,
        GetOverlayTexture: fn(VROverlayHandle_t, *mut *mut c_void, *mut c_void, *mut u32, *mut u32, *mut u32, *mut ETextureType, *mut EColorSpace, *mut VRTextureBounds_t) -> EVROverlayError,
        ReleaseNativeOverlayHandle: fn(VROverlayHandle_t, *mut c_void) -> EVROverlayError,
        GetOverlayTextureSize: fn(VROverlayHandle_t, *mut u32, *mut u32) -> EVROverlayError,
        CreateDashboardOverlay: fn(*const c_char, *const c_char, *mut VROverlayHandle_t, *mut VROverlayHandle_t) -> EVROverlayError,
        IsDashboardVisible: fn() -> bool,
        IsActiveDashboardOverlay: fn(VROverlayHandle_t) -> bool,
        SetDashboardOverlaySceneProcess: fn(VROverlayHandle_t, u32) -> EVROverlayError,
        GetDashboardOverlaySceneProcess: fn(VROverlayHandle_t, *mut u32) -> EVROverlayError,
        ShowDashboard: fn(*const c_char) -> (),
        GetPrimaryDashboardDevice: fn() -> TrackedDeviceIndex_t,
        ShowKeyboard: fn(i32, i32, u32, *const c_char, u32, *const c_char, u64) -> EVROverlayError,
        ShowKeyboardForOverlay: fn(VROverlayHandle_t, i32, i32, u32, *const c_char, u32, *const c_char, u64) -> EVROverlayError,
        GetKeyboardText: fn(*mut c_char, u32) -> u32,
        HideKeyboard: fn() -> (),
        SetKeyboardTransformAbsolute: fn(ETrackingUniverseOrigin, *const HmdMatrix34_t) -> (),
        SetKeyboardPositionForOverlay: fn(VROverlayHandle_t, HmdRect2_t) -> (),
        ShowMessageOverlay: fn(*const c_char, *const c_char, *const c_char, *const c_char, *const c_char, *const c_char) -> VRMessageOverlayResponse,
        CloseMessageOverlay: fn() -> (),
    ]
);

def_dual_vtables!(
    OverlayVTable026, OverlayFnTable026,
    [
        FindOverlay: fn(*const c_char, *mut VROverlayHandle_t) -> EVROverlayError,
        CreateOverlay: fn(*const c_char, *const c_char, *mut VROverlayHandle_t) -> EVROverlayError,
        DestroyOverlay: fn(VROverlayHandle_t) -> EVROverlayError,
        GetOverlayKey: fn(VROverlayHandle_t, *mut c_char, u32, *mut EVROverlayError) -> u32,
        GetOverlayName: fn(VROverlayHandle_t, *mut c_char, u32, *mut EVROverlayError) -> u32,
        SetOverlayName: fn(VROverlayHandle_t, *const c_char) -> EVROverlayError,
        GetOverlayImageData: fn(VROverlayHandle_t, *mut c_void, u32, *mut u32, *mut u32) -> EVROverlayError,
        GetOverlayErrorNameFromEnum: fn(EVROverlayError) -> *const c_char,
        SetOverlayRenderingPid: fn(VROverlayHandle_t, u32) -> EVROverlayError,
        GetOverlayRenderingPid: fn(VROverlayHandle_t) -> u32,
        SetOverlayFlag: fn(VROverlayHandle_t, VROverlayFlags, bool) -> EVROverlayError,
        GetOverlayFlag: fn(VROverlayHandle_t, VROverlayFlags, *mut bool) -> EVROverlayError,
        GetOverlayFlags: fn(VROverlayHandle_t, *mut u32) -> EVROverlayError,
        SetOverlayColor: fn(VROverlayHandle_t, f32, f32, f32) -> EVROverlayError,
        GetOverlayColor: fn(VROverlayHandle_t, *mut f32, *mut f32, *mut f32) -> EVROverlayError,
        SetOverlayAlpha: fn(VROverlayHandle_t, f32) -> EVROverlayError,
        GetOverlayAlpha: fn(VROverlayHandle_t, *mut f32) -> EVROverlayError,
        SetOverlayTexelAspect: fn(VROverlayHandle_t, f32) -> EVROverlayError,
        GetOverlayTexelAspect: fn(VROverlayHandle_t, *mut f32) -> EVROverlayError,
        SetOverlaySortOrder: fn(VROverlayHandle_t, u32) -> EVROverlayError,
        GetOverlaySortOrder: fn(VROverlayHandle_t, *mut u32) -> EVROverlayError,
        SetOverlayWidthInMeters: fn(VROverlayHandle_t, f32) -> EVROverlayError,
        GetOverlayWidthInMeters: fn(VROverlayHandle_t, *mut f32) -> EVROverlayError,
        SetOverlayCurvature: fn(VROverlayHandle_t, f32) -> EVROverlayError,
        GetOverlayCurvature: fn(VROverlayHandle_t, *mut f32) -> EVROverlayError,
        SetOverlayPreCurvePitch: fn(VROverlayHandle_t, f32) -> EVROverlayError,
        GetOverlayPreCurvePitch: fn(VROverlayHandle_t, *mut f32) -> EVROverlayError,
        SetOverlayTextureColorSpace: fn(VROverlayHandle_t, EColorSpace) -> EVROverlayError,
        GetOverlayTextureColorSpace: fn(VROverlayHandle_t, *mut EColorSpace) -> EVROverlayError,
        SetOverlayTextureBounds: fn(VROverlayHandle_t, *const VRTextureBounds_t) -> EVROverlayError,
        GetOverlayTextureBounds: fn(VROverlayHandle_t, *mut VRTextureBounds_t) -> EVROverlayError,
        GetOverlayTransformType: fn(VROverlayHandle_t, *mut VROverlayTransformType) -> EVROverlayError,
        SetOverlayTransformAbsolute: fn(VROverlayHandle_t, ETrackingUniverseOrigin, *const HmdMatrix34_t) -> EVROverlayError,
        GetOverlayTransformAbsolute: fn(VROverlayHandle_t, *mut ETrackingUniverseOrigin, *mut HmdMatrix34_t) -> EVROverlayError,
        SetOverlayTransformTrackedDeviceRelative: fn(VROverlayHandle_t, TrackedDeviceIndex_t, *const HmdMatrix34_t) -> EVROverlayError,
        GetOverlayTransformTrackedDeviceRelative: fn(VROverlayHandle_t, *mut TrackedDeviceIndex_t, *mut HmdMatrix34_t) -> EVROverlayError,
        SetOverlayTransformTrackedDeviceComponent: fn(VROverlayHandle_t, TrackedDeviceIndex_t, *const c_char) -> EVROverlayError,
        GetOverlayTransformTrackedDeviceComponent: fn(VROverlayHandle_t, *mut TrackedDeviceIndex_t, *mut c_char, u32) -> EVROverlayError,
        GetOverlayTransformOverlayRelative: fn(VROverlayHandle_t, *mut VROverlayHandle_t, *mut HmdMatrix34_t) -> EVROverlayError,
        SetOverlayTransformOverlayRelative: fn(VROverlayHandle_t, VROverlayHandle_t, *const HmdMatrix34_t) -> EVROverlayError,
        SetOverlayTransformCursor: fn(VROverlayHandle_t, *const HmdVector2_t) -> EVROverlayError,
        GetOverlayTransformCursor: fn(VROverlayHandle_t, *mut HmdVector2_t) -> EVROverlayError,
        SetOverlayTransformProjection: fn(VROverlayHandle_t, ETrackingUniverseOrigin, *const HmdMatrix34_t, *const c_void, EVREye) -> EVROverlayError,
        ShowOverlay: fn(VROverlayHandle_t) -> EVROverlayError,
        HideOverlay: fn(VROverlayHandle_t) -> EVROverlayError,
        IsOverlayVisible: fn(VROverlayHandle_t) -> bool,
        GetTransformForOverlayCoordinates: fn(VROverlayHandle_t, ETrackingUniverseOrigin, HmdVector2_t, *mut HmdMatrix34_t) -> EVROverlayError,
        WaitFrameSync: fn(u32) -> EVROverlayError,
        PollNextOverlayEvent: fn(VROverlayHandle_t, *mut VREvent_t, u32) -> bool,
        GetOverlayInputMethod: fn(VROverlayHandle_t, *mut VROverlayInputMethod) -> EVROverlayError,
        SetOverlayInputMethod: fn(VROverlayHandle_t, VROverlayInputMethod) -> EVROverlayError,
        GetOverlayMouseScale: fn(VROverlayHandle_t, *mut HmdVector2_t) -> EVROverlayError,
        SetOverlayMouseScale: fn(VROverlayHandle_t, *const HmdVector2_t) -> EVROverlayError,
        ComputeOverlayIntersection: fn(VROverlayHandle_t, *const c_void, *mut c_void) -> bool,
        IsHoverTargetOverlay: fn(VROverlayHandle_t) -> bool,
        SetOverlayIntersectionMask: fn(VROverlayHandle_t, *mut c_void, u32, u32) -> EVROverlayError,
        TriggerLaserMouseHapticVibration: fn(VROverlayHandle_t, f32, f32, f32) -> EVROverlayError,
        SetOverlayCursor: fn(VROverlayHandle_t, VROverlayHandle_t) -> EVROverlayError,
        SetOverlayCursorPositionOverride: fn(VROverlayHandle_t, *const HmdVector2_t) -> EVROverlayError,
        ClearOverlayCursorPositionOverride: fn(VROverlayHandle_t) -> EVROverlayError,
        SetOverlayTexture: fn(VROverlayHandle_t, *const Texture_t) -> EVROverlayError,
        ClearOverlayTexture: fn(VROverlayHandle_t) -> EVROverlayError,
        SetOverlayRaw: fn(VROverlayHandle_t, *mut c_void, u32, u32, u32) -> EVROverlayError,
        SetOverlayFromFile: fn(VROverlayHandle_t, *const c_char) -> EVROverlayError,
        GetOverlayTexture: fn(VROverlayHandle_t, *mut *mut c_void, *mut c_void, *mut u32, *mut u32, *mut u32, *mut ETextureType, *mut EColorSpace, *mut VRTextureBounds_t) -> EVROverlayError,
        ReleaseNativeOverlayHandle: fn(VROverlayHandle_t, *mut c_void) -> EVROverlayError,
        GetOverlayTextureSize: fn(VROverlayHandle_t, *mut u32, *mut u32) -> EVROverlayError,
        CreateDashboardOverlay: fn(*const c_char, *const c_char, *mut VROverlayHandle_t, *mut VROverlayHandle_t) -> EVROverlayError,
        IsDashboardVisible: fn() -> bool,
        IsActiveDashboardOverlay: fn(VROverlayHandle_t) -> bool,
        SetDashboardOverlaySceneProcess: fn(VROverlayHandle_t, u32) -> EVROverlayError,
        GetDashboardOverlaySceneProcess: fn(VROverlayHandle_t, *mut u32) -> EVROverlayError,
        ShowDashboard: fn(*const c_char) -> (),
        GetPrimaryDashboardDevice: fn() -> TrackedDeviceIndex_t,
        ShowKeyboard: fn(i32, i32, u32, *const c_char, u32, *const c_char, u64) -> EVROverlayError,
        ShowKeyboardForOverlay: fn(VROverlayHandle_t, i32, i32, u32, *const c_char, u32, *const c_char, u64) -> EVROverlayError,
        GetKeyboardText: fn(*mut c_char, u32) -> u32,
        HideKeyboard: fn() -> (),
        SetKeyboardTransformAbsolute: fn(ETrackingUniverseOrigin, *const HmdMatrix34_t) -> (),
        SetKeyboardPositionForOverlay: fn(VROverlayHandle_t, HmdRect2_t) -> (),
        ShowMessageOverlay: fn(*const c_char, *const c_char, *const c_char, *const c_char, *const c_char, *const c_char) -> VRMessageOverlayResponse,
        CloseMessageOverlay: fn() -> (),
    ]
);

def_dual_vtables!(
    OverlayVTable027, OverlayFnTable027,
    [
        FindOverlay: fn(*const c_char, *mut VROverlayHandle_t) -> EVROverlayError,
        CreateOverlay: fn(*const c_char, *const c_char, *mut VROverlayHandle_t) -> EVROverlayError,
        DestroyOverlay: fn(VROverlayHandle_t) -> EVROverlayError,
        GetOverlayKey: fn(VROverlayHandle_t, *mut c_char, u32, *mut EVROverlayError) -> u32,
        GetOverlayName: fn(VROverlayHandle_t, *mut c_char, u32, *mut EVROverlayError) -> u32,
        SetOverlayName: fn(VROverlayHandle_t, *const c_char) -> EVROverlayError,
        GetOverlayImageData: fn(VROverlayHandle_t, *mut c_void, u32, *mut u32, *mut u32) -> EVROverlayError,
        GetOverlayErrorNameFromEnum: fn(EVROverlayError) -> *const c_char,
        SetOverlayRenderingPid: fn(VROverlayHandle_t, u32) -> EVROverlayError,
        GetOverlayRenderingPid: fn(VROverlayHandle_t) -> u32,
        SetOverlayFlag: fn(VROverlayHandle_t, VROverlayFlags, bool) -> EVROverlayError,
        GetOverlayFlag: fn(VROverlayHandle_t, VROverlayFlags, *mut bool) -> EVROverlayError,
        GetOverlayFlags: fn(VROverlayHandle_t, *mut u32) -> EVROverlayError,
        SetOverlayColor: fn(VROverlayHandle_t, f32, f32, f32) -> EVROverlayError,
        GetOverlayColor: fn(VROverlayHandle_t, *mut f32, *mut f32, *mut f32) -> EVROverlayError,
        SetOverlayAlpha: fn(VROverlayHandle_t, f32) -> EVROverlayError,
        GetOverlayAlpha: fn(VROverlayHandle_t, *mut f32) -> EVROverlayError,
        SetOverlayTexelAspect: fn(VROverlayHandle_t, f32) -> EVROverlayError,
        GetOverlayTexelAspect: fn(VROverlayHandle_t, *mut f32) -> EVROverlayError,
        SetOverlaySortOrder: fn(VROverlayHandle_t, u32) -> EVROverlayError,
        GetOverlaySortOrder: fn(VROverlayHandle_t, *mut u32) -> EVROverlayError,
        SetOverlayWidthInMeters: fn(VROverlayHandle_t, f32) -> EVROverlayError,
        GetOverlayWidthInMeters: fn(VROverlayHandle_t, *mut f32) -> EVROverlayError,
        SetOverlayCurvature: fn(VROverlayHandle_t, f32) -> EVROverlayError,
        GetOverlayCurvature: fn(VROverlayHandle_t, *mut f32) -> EVROverlayError,
        SetOverlayPreCurvePitch: fn(VROverlayHandle_t, f32) -> EVROverlayError,
        GetOverlayPreCurvePitch: fn(VROverlayHandle_t, *mut f32) -> EVROverlayError,
        SetOverlayTextureColorSpace: fn(VROverlayHandle_t, EColorSpace) -> EVROverlayError,
        GetOverlayTextureColorSpace: fn(VROverlayHandle_t, *mut EColorSpace) -> EVROverlayError,
        SetOverlayTextureBounds: fn(VROverlayHandle_t, *const VRTextureBounds_t) -> EVROverlayError,
        GetOverlayTextureBounds: fn(VROverlayHandle_t, *mut VRTextureBounds_t) -> EVROverlayError,
        GetOverlayTransformType: fn(VROverlayHandle_t, *mut VROverlayTransformType) -> EVROverlayError,
        SetOverlayTransformAbsolute: fn(VROverlayHandle_t, ETrackingUniverseOrigin, *const HmdMatrix34_t) -> EVROverlayError,
        GetOverlayTransformAbsolute: fn(VROverlayHandle_t, *mut ETrackingUniverseOrigin, *mut HmdMatrix34_t) -> EVROverlayError,
        SetOverlayTransformTrackedDeviceRelative: fn(VROverlayHandle_t, TrackedDeviceIndex_t, *const HmdMatrix34_t) -> EVROverlayError,
        GetOverlayTransformTrackedDeviceRelative: fn(VROverlayHandle_t, *mut TrackedDeviceIndex_t, *mut HmdMatrix34_t) -> EVROverlayError,
        SetOverlayTransformTrackedDeviceComponent: fn(VROverlayHandle_t, TrackedDeviceIndex_t, *const c_char) -> EVROverlayError,
        GetOverlayTransformTrackedDeviceComponent: fn(VROverlayHandle_t, *mut TrackedDeviceIndex_t, *mut c_char, u32) -> EVROverlayError,
        SetOverlayTransformCursor: fn(VROverlayHandle_t, *const HmdVector2_t) -> EVROverlayError,
        GetOverlayTransformCursor: fn(VROverlayHandle_t, *mut HmdVector2_t) -> EVROverlayError,
        SetOverlayTransformProjection: fn(VROverlayHandle_t, ETrackingUniverseOrigin, *const HmdMatrix34_t, *const c_void, EVREye) -> EVROverlayError,
        ShowOverlay: fn(VROverlayHandle_t) -> EVROverlayError,
        HideOverlay: fn(VROverlayHandle_t) -> EVROverlayError,
        IsOverlayVisible: fn(VROverlayHandle_t) -> bool,
        GetTransformForOverlayCoordinates: fn(VROverlayHandle_t, ETrackingUniverseOrigin, HmdVector2_t, *mut HmdMatrix34_t) -> EVROverlayError,
        WaitFrameSync: fn(u32) -> EVROverlayError,
        PollNextOverlayEvent: fn(VROverlayHandle_t, *mut VREvent_t, u32) -> bool,
        GetOverlayInputMethod: fn(VROverlayHandle_t, *mut VROverlayInputMethod) -> EVROverlayError,
        SetOverlayInputMethod: fn(VROverlayHandle_t, VROverlayInputMethod) -> EVROverlayError,
        GetOverlayMouseScale: fn(VROverlayHandle_t, *mut HmdVector2_t) -> EVROverlayError,
        SetOverlayMouseScale: fn(VROverlayHandle_t, *const HmdVector2_t) -> EVROverlayError,
        ComputeOverlayIntersection: fn(VROverlayHandle_t, *const c_void, *mut c_void) -> bool,
        IsHoverTargetOverlay: fn(VROverlayHandle_t) -> bool,
        SetOverlayIntersectionMask: fn(VROverlayHandle_t, *mut c_void, u32, u32) -> EVROverlayError,
        TriggerLaserMouseHapticVibration: fn(VROverlayHandle_t, f32, f32, f32) -> EVROverlayError,
        SetOverlayCursor: fn(VROverlayHandle_t, VROverlayHandle_t) -> EVROverlayError,
        SetOverlayCursorPositionOverride: fn(VROverlayHandle_t, *const HmdVector2_t) -> EVROverlayError,
        ClearOverlayCursorPositionOverride: fn(VROverlayHandle_t) -> EVROverlayError,
        SetOverlayTexture: fn(VROverlayHandle_t, *const Texture_t) -> EVROverlayError,
        ClearOverlayTexture: fn(VROverlayHandle_t) -> EVROverlayError,
        SetOverlayRaw: fn(VROverlayHandle_t, *mut c_void, u32, u32, u32) -> EVROverlayError,
        SetOverlayFromFile: fn(VROverlayHandle_t, *const c_char) -> EVROverlayError,
        GetOverlayTexture: fn(VROverlayHandle_t, *mut *mut c_void, *mut c_void, *mut u32, *mut u32, *mut u32, *mut ETextureType, *mut EColorSpace, *mut VRTextureBounds_t) -> EVROverlayError,
        ReleaseNativeOverlayHandle: fn(VROverlayHandle_t, *mut c_void) -> EVROverlayError,
        GetOverlayTextureSize: fn(VROverlayHandle_t, *mut u32, *mut u32) -> EVROverlayError,
        CreateDashboardOverlay: fn(*const c_char, *const c_char, *mut VROverlayHandle_t, *mut VROverlayHandle_t) -> EVROverlayError,
        IsDashboardVisible: fn() -> bool,
        IsActiveDashboardOverlay: fn(VROverlayHandle_t) -> bool,
        SetDashboardOverlaySceneProcess: fn(VROverlayHandle_t, u32) -> EVROverlayError,
        GetDashboardOverlaySceneProcess: fn(VROverlayHandle_t, *mut u32) -> EVROverlayError,
        ShowDashboard: fn(*const c_char) -> (),
        GetPrimaryDashboardDevice: fn() -> TrackedDeviceIndex_t,
        ShowKeyboard: fn(i32, i32, u32, *const c_char, u32, *const c_char, u64) -> EVROverlayError,
        ShowKeyboardForOverlay: fn(VROverlayHandle_t, i32, i32, u32, *const c_char, u32, *const c_char, u64) -> EVROverlayError,
        GetKeyboardText: fn(*mut c_char, u32) -> u32,
        HideKeyboard: fn() -> (),
        SetKeyboardTransformAbsolute: fn(ETrackingUniverseOrigin, *const HmdMatrix34_t) -> (),
        SetKeyboardPositionForOverlay: fn(VROverlayHandle_t, HmdRect2_t) -> (),
        ShowMessageOverlay: fn(*const c_char, *const c_char, *const c_char, *const c_char, *const c_char, *const c_char) -> VRMessageOverlayResponse,
        CloseMessageOverlay: fn() -> (),
    ]
);

def_dual_vtables!(
    OverlayVTable028, OverlayFnTable028,
    [
        FindOverlay: fn(*const c_char, *mut VROverlayHandle_t) -> EVROverlayError,
        CreateOverlay: fn(*const c_char, *const c_char, *mut VROverlayHandle_t) -> EVROverlayError,
        CreateSubviewOverlay: fn(VROverlayHandle_t, *const c_char, *const c_char, *mut VROverlayHandle_t) -> EVROverlayError,
        DestroyOverlay: fn(VROverlayHandle_t) -> EVROverlayError,
        GetOverlayKey: fn(VROverlayHandle_t, *mut c_char, u32, *mut EVROverlayError) -> u32,
        GetOverlayName: fn(VROverlayHandle_t, *mut c_char, u32, *mut EVROverlayError) -> u32,
        SetOverlayName: fn(VROverlayHandle_t, *const c_char) -> EVROverlayError,
        GetOverlayImageData: fn(VROverlayHandle_t, *mut c_void, u32, *mut u32, *mut u32) -> EVROverlayError,
        GetOverlayErrorNameFromEnum: fn(EVROverlayError) -> *const c_char,
        SetOverlayRenderingPid: fn(VROverlayHandle_t, u32) -> EVROverlayError,
        GetOverlayRenderingPid: fn(VROverlayHandle_t) -> u32,
        SetOverlayFlag: fn(VROverlayHandle_t, VROverlayFlags, bool) -> EVROverlayError,
        GetOverlayFlag: fn(VROverlayHandle_t, VROverlayFlags, *mut bool) -> EVROverlayError,
        GetOverlayFlags: fn(VROverlayHandle_t, *mut u32) -> EVROverlayError,
        SetOverlayColor: fn(VROverlayHandle_t, f32, f32, f32) -> EVROverlayError,
        GetOverlayColor: fn(VROverlayHandle_t, *mut f32, *mut f32, *mut f32) -> EVROverlayError,
        SetOverlayAlpha: fn(VROverlayHandle_t, f32) -> EVROverlayError,
        GetOverlayAlpha: fn(VROverlayHandle_t, *mut f32) -> EVROverlayError,
        SetOverlayTexelAspect: fn(VROverlayHandle_t, f32) -> EVROverlayError,
        GetOverlayTexelAspect: fn(VROverlayHandle_t, *mut f32) -> EVROverlayError,
        SetOverlaySortOrder: fn(VROverlayHandle_t, u32) -> EVROverlayError,
        GetOverlaySortOrder: fn(VROverlayHandle_t, *mut u32) -> EVROverlayError,
        SetOverlayWidthInMeters: fn(VROverlayHandle_t, f32) -> EVROverlayError,
        GetOverlayWidthInMeters: fn(VROverlayHandle_t, *mut f32) -> EVROverlayError,
        SetOverlayCurvature: fn(VROverlayHandle_t, f32) -> EVROverlayError,
        GetOverlayCurvature: fn(VROverlayHandle_t, *mut f32) -> EVROverlayError,
        SetOverlayPreCurvePitch: fn(VROverlayHandle_t, f32) -> EVROverlayError,
        GetOverlayPreCurvePitch: fn(VROverlayHandle_t, *mut f32) -> EVROverlayError,
        SetOverlayTextureColorSpace: fn(VROverlayHandle_t, EColorSpace) -> EVROverlayError,
        GetOverlayTextureColorSpace: fn(VROverlayHandle_t, *mut EColorSpace) -> EVROverlayError,
        SetOverlayTextureBounds: fn(VROverlayHandle_t, *const VRTextureBounds_t) -> EVROverlayError,
        GetOverlayTextureBounds: fn(VROverlayHandle_t, *mut VRTextureBounds_t) -> EVROverlayError,
        GetOverlayTransformType: fn(VROverlayHandle_t, *mut VROverlayTransformType) -> EVROverlayError,
        SetOverlayTransformAbsolute: fn(VROverlayHandle_t, ETrackingUniverseOrigin, *const HmdMatrix34_t) -> EVROverlayError,
        GetOverlayTransformAbsolute: fn(VROverlayHandle_t, *mut ETrackingUniverseOrigin, *mut HmdMatrix34_t) -> EVROverlayError,
        SetOverlayTransformTrackedDeviceRelative: fn(VROverlayHandle_t, TrackedDeviceIndex_t, *const HmdMatrix34_t) -> EVROverlayError,
        GetOverlayTransformTrackedDeviceRelative: fn(VROverlayHandle_t, *mut TrackedDeviceIndex_t, *mut HmdMatrix34_t) -> EVROverlayError,
        SetOverlayTransformTrackedDeviceComponent: fn(VROverlayHandle_t, TrackedDeviceIndex_t, *const c_char) -> EVROverlayError,
        GetOverlayTransformTrackedDeviceComponent: fn(VROverlayHandle_t, *mut TrackedDeviceIndex_t, *mut c_char, u32) -> EVROverlayError,
        SetOverlayTransformCursor: fn(VROverlayHandle_t, *const HmdVector2_t) -> EVROverlayError,
        GetOverlayTransformCursor: fn(VROverlayHandle_t, *mut HmdVector2_t) -> EVROverlayError,
        SetOverlayTransformProjection: fn(VROverlayHandle_t, ETrackingUniverseOrigin, *const HmdMatrix34_t, *const c_void, EVREye) -> EVROverlayError,
        SetSubviewPosition: fn(VROverlayHandle_t, f32, f32) -> EVROverlayError,
        ShowOverlay: fn(VROverlayHandle_t) -> EVROverlayError,
        HideOverlay: fn(VROverlayHandle_t) -> EVROverlayError,
        IsOverlayVisible: fn(VROverlayHandle_t) -> bool,
        GetTransformForOverlayCoordinates: fn(VROverlayHandle_t, ETrackingUniverseOrigin, HmdVector2_t, *mut HmdMatrix34_t) -> EVROverlayError,
        WaitFrameSync: fn(u32) -> EVROverlayError,
        PollNextOverlayEvent: fn(VROverlayHandle_t, *mut VREvent_t, u32) -> bool,
        GetOverlayInputMethod: fn(VROverlayHandle_t, *mut VROverlayInputMethod) -> EVROverlayError,
        SetOverlayInputMethod: fn(VROverlayHandle_t, VROverlayInputMethod) -> EVROverlayError,
        GetOverlayMouseScale: fn(VROverlayHandle_t, *mut HmdVector2_t) -> EVROverlayError,
        SetOverlayMouseScale: fn(VROverlayHandle_t, *const HmdVector2_t) -> EVROverlayError,
        ComputeOverlayIntersection: fn(VROverlayHandle_t, *const c_void, *mut c_void) -> bool,
        IsHoverTargetOverlay: fn(VROverlayHandle_t) -> bool,
        SetOverlayIntersectionMask: fn(VROverlayHandle_t, *mut c_void, u32, u32) -> EVROverlayError,
        TriggerLaserMouseHapticVibration: fn(VROverlayHandle_t, f32, f32, f32) -> EVROverlayError,
        SetOverlayCursor: fn(VROverlayHandle_t, VROverlayHandle_t) -> EVROverlayError,
        SetOverlayCursorPositionOverride: fn(VROverlayHandle_t, *const HmdVector2_t) -> EVROverlayError,
        ClearOverlayCursorPositionOverride: fn(VROverlayHandle_t) -> EVROverlayError,
        SetOverlayTexture: fn(VROverlayHandle_t, *const Texture_t) -> EVROverlayError,
        ClearOverlayTexture: fn(VROverlayHandle_t) -> EVROverlayError,
        SetOverlayRaw: fn(VROverlayHandle_t, *mut c_void, u32, u32, u32) -> EVROverlayError,
        SetOverlayFromFile: fn(VROverlayHandle_t, *const c_char) -> EVROverlayError,
        GetOverlayTexture: fn(VROverlayHandle_t, *mut *mut c_void, *mut c_void, *mut u32, *mut u32, *mut u32, *mut ETextureType, *mut EColorSpace, *mut VRTextureBounds_t) -> EVROverlayError,
        ReleaseNativeOverlayHandle: fn(VROverlayHandle_t, *mut c_void) -> EVROverlayError,
        GetOverlayTextureSize: fn(VROverlayHandle_t, *mut u32, *mut u32) -> EVROverlayError,
        CreateDashboardOverlay: fn(*const c_char, *const c_char, *mut VROverlayHandle_t, *mut VROverlayHandle_t) -> EVROverlayError,
        IsDashboardVisible: fn() -> bool,
        IsActiveDashboardOverlay: fn(VROverlayHandle_t) -> bool,
        SetDashboardOverlaySceneProcess: fn(VROverlayHandle_t, u32) -> EVROverlayError,
        GetDashboardOverlaySceneProcess: fn(VROverlayHandle_t, *mut u32) -> EVROverlayError,
        ShowDashboard: fn(*const c_char) -> (),
        GetPrimaryDashboardDevice: fn() -> TrackedDeviceIndex_t,
        ShowKeyboard: fn(i32, i32, u32, *const c_char, u32, *const c_char, u64) -> EVROverlayError,
        ShowKeyboardForOverlay: fn(VROverlayHandle_t, i32, i32, u32, *const c_char, u32, *const c_char, u64) -> EVROverlayError,
        GetKeyboardText: fn(*mut c_char, u32) -> u32,
        HideKeyboard: fn() -> (),
        SetKeyboardTransformAbsolute: fn(ETrackingUniverseOrigin, *const HmdMatrix34_t) -> (),
        SetKeyboardPositionForOverlay: fn(VROverlayHandle_t, HmdRect2_t) -> (),
        ShowMessageOverlay: fn(*const c_char, *const c_char, *const c_char, *const c_char, *const c_char, *const c_char) -> VRMessageOverlayResponse,
        CloseMessageOverlay: fn() -> (),
    ]
);

// IVROverlayView_003 (4 methods)
def_dual_vtables!(
    OverlayViewVTable003, OverlayViewFnTable003,
    [
        AcquireOverlayView: fn(VROverlayHandle_t, *mut VRNativeDevice_t, *mut VROverlayView_t, u32) -> EVROverlayError,
        ReleaseOverlayView: fn(*mut VROverlayView_t) -> EVROverlayError,
        PostOverlayEvent: fn(VROverlayHandle_t, *const VREvent_t) -> (),
        IsViewingPermitted: fn(VROverlayHandle_t) -> bool,
    ]
);

// IVRRenderModels_005 / 006 (19 methods)
def_dual_vtables!(
    RenderModelsVTable006, RenderModelsFnTable006,
    [
        LoadRenderModel_Async: fn(*const c_char, *mut *mut RenderModel_t) -> EVRRenderModelError,
        FreeRenderModel: fn(*mut RenderModel_t) -> (),
        LoadTexture_Async: fn(TextureID_t, *mut *mut RenderModel_TextureMap_t) -> EVRRenderModelError,
        FreeTexture: fn(*mut RenderModel_TextureMap_t) -> (),
        LoadTextureD3D11_Async: fn(TextureID_t, *mut c_void, *mut *mut c_void) -> EVRRenderModelError,
        LoadIntoTextureD3D11_Async: fn(TextureID_t, *mut c_void) -> EVRRenderModelError,
        FreeTextureD3D11: fn(*mut c_void) -> (),
        GetRenderModelName: fn(u32, *mut c_char, u32) -> u32,
        GetRenderModelCount: fn() -> u32,
        GetComponentCount: fn(*const c_char) -> u32,
        GetComponentName: fn(*const c_char, u32, *mut c_char, u32) -> u32,
        GetComponentButtonMask: fn(*const c_char, *const c_char) -> u64,
        GetComponentRenderModelName: fn(*const c_char, *const c_char, *mut c_char, u32) -> u32,
        GetComponentStateForDevicePath: fn(*const c_char, *const c_char, VRInputValueHandle_t, *const RenderModel_ControllerMode_State_t, *mut RenderModel_ComponentState_t) -> bool,
        GetComponentState: fn(*const c_char, *const c_char, *const VRControllerState001_t, *const RenderModel_ControllerMode_State_t, *mut RenderModel_ComponentState_t) -> bool,
        RenderModelHasComponent: fn(*const c_char, *const c_char) -> bool,
        GetRenderModelThumbnailURL: fn(*const c_char, *mut c_char, u32, *mut EVRRenderModelError) -> u32,
        GetRenderModelOriginalPath: fn(*const c_char, *mut c_char, u32, *mut EVRRenderModelError) -> u32,
        GetRenderModelErrorNameFromEnum: fn(EVRRenderModelError) -> *const c_char,
    ]
);

// IVRExtendedDisplay_001 (3 methods)
def_dual_vtables!(
    ExtDisplayVTable001, ExtDisplayFnTable001,
    [
        GetWindowBounds: fn(*mut i32, *mut i32, *mut u32, *mut u32) -> (),
        GetEyeOutputViewport: fn(EVREye, *mut u32, *mut u32, *mut u32, *mut u32) -> (),
        GetDXGIOutputInfo: fn(*mut i32, *mut i32) -> (),
    ]
);

// IVRScreenshots_001 (7 methods)
def_dual_vtables!(
    ScreenshotsVTable001, ScreenshotsFnTable001,
    [
        RequestScreenshot: fn(*mut ScreenshotHandle_t, EVRScreenshotType, *const c_char, *const c_char) -> EVRScreenshotError,
        HookScreenshot: fn(*const EVRScreenshotType, i32) -> EVRScreenshotError,
        GetScreenshotPropertyType: fn(ScreenshotHandle_t, *mut EVRScreenshotError) -> EVRScreenshotType,
        GetScreenshotPropertyFilename: fn(ScreenshotHandle_t, EVRScreenshotPropertyFilenames, *mut c_char, u32, *mut EVRScreenshotError) -> u32,
        UpdateScreenshotProgress: fn(ScreenshotHandle_t, f32) -> EVRScreenshotError,
        TakeStereoScreenshot: fn(*mut ScreenshotHandle_t, *const c_char, *const c_char) -> EVRScreenshotError,
        SubmitScreenshot: fn(ScreenshotHandle_t, EVRScreenshotType, *const c_char, *const c_char) -> EVRScreenshotError,
    ]
);

static SETTINGS_CXX_002: CxxObject<SettingsVTable002> = CxxObject {
    vtable: &SettingsVTable002::INIT,
};
static SETTINGS_CXX_003: CxxObject<SettingsVTable003> = CxxObject {
    vtable: &SettingsVTable003::INIT,
};
static mut SETTINGS_FNTBL_002: SettingsFnTable002 = SettingsFnTable002::INIT;
static mut SETTINGS_FNTBL_003: SettingsFnTable003 = SettingsFnTable003::INIT;

static CHAPERONE_CXX_003: CxxObject<ChaperoneVTable003> = CxxObject {
    vtable: &ChaperoneVTable003::INIT,
};
static CHAPERONE_CXX_004: CxxObject<ChaperoneVTable004> = CxxObject {
    vtable: &ChaperoneVTable004::INIT,
};
static mut CHAPERONE_FNTBL_003: ChaperoneFnTable003 = ChaperoneFnTable003::INIT;
static mut CHAPERONE_FNTBL_004: ChaperoneFnTable004 = ChaperoneFnTable004::INIT;

static APPS_CXX_007: CxxObject<AppsVTable007> = CxxObject {
    vtable: &AppsVTable007::INIT,
};
static APPS_CXX_008: CxxObject<AppsVTable008> = CxxObject {
    vtable: &AppsVTable008::INIT,
};
static mut APPS_FNTBL_007: AppsFnTable007 = AppsFnTable007::INIT;
static mut APPS_FNTBL_008: AppsFnTable008 = AppsFnTable008::INIT;

static OVERLAY_CXX_025: CxxObject<OverlayVTable025> = CxxObject {
    vtable: &OverlayVTable025::INIT,
};
static OVERLAY_CXX_026: CxxObject<OverlayVTable026> = CxxObject {
    vtable: &OverlayVTable026::INIT,
};
static OVERLAY_CXX_027: CxxObject<OverlayVTable027> = CxxObject {
    vtable: &OverlayVTable027::INIT,
};
static OVERLAY_CXX_028: CxxObject<OverlayVTable028> = CxxObject {
    vtable: &OverlayVTable028::INIT,
};
static mut OVERLAY_FNTBL_025: OverlayFnTable025 = OverlayFnTable025::INIT;
static mut OVERLAY_FNTBL_026: OverlayFnTable026 = OverlayFnTable026::INIT;
static mut OVERLAY_FNTBL_027: OverlayFnTable027 = OverlayFnTable027::INIT;
static mut OVERLAY_FNTBL_028: OverlayFnTable028 = OverlayFnTable028::INIT;
static OVERLAYVIEW_CXX_003: CxxObject<OverlayViewVTable003> = CxxObject {
    vtable: &OverlayViewVTable003::INIT,
};
static mut OVERLAYVIEW_FNTBL_003: OverlayViewFnTable003 = OverlayViewFnTable003::INIT;

static RENDERMODELS_CXX_006: CxxObject<RenderModelsVTable006> = CxxObject {
    vtable: &RenderModelsVTable006::INIT,
};
static mut RENDERMODELS_FNTBL_006: RenderModelsFnTable006 = RenderModelsFnTable006::INIT;

static EXTDISPLAY_CXX_001: CxxObject<ExtDisplayVTable001> = CxxObject {
    vtable: &ExtDisplayVTable001::INIT,
};
static mut EXTDISPLAY_FNTBL_001: ExtDisplayFnTable001 = ExtDisplayFnTable001::INIT;
static SCREENSHOTS_CXX_001: CxxObject<ScreenshotsVTable001> = CxxObject {
    vtable: &ScreenshotsVTable001::INIT,
};
static mut SCREENSHOTS_FNTBL_001: ScreenshotsFnTable001 = ScreenshotsFnTable001::INIT;

pub fn get_settings_cxx(version: &str) -> Result<*mut c_void, EVRInitError> {
    match version {
        "IVRSettings_002" => Ok(&SETTINGS_CXX_002 as *const _ as *mut _),
        "IVRSettings_003" => Ok(&SETTINGS_CXX_003 as *const _ as *mut _),
        _ => Err(VRInitError_Init_InterfaceNotFound),
    }
}
pub fn get_settings_fn_table(version: &str) -> Result<*mut c_void, EVRInitError> {
    match version {
        "IVRSettings_002" => Ok(std::ptr::addr_of_mut!(SETTINGS_FNTBL_002).cast()),
        "IVRSettings_003" => Ok(std::ptr::addr_of_mut!(SETTINGS_FNTBL_003).cast()),
        _ => Err(VRInitError_Init_InterfaceNotFound),
    }
}

pub fn get_chaperone_cxx(version: &str) -> Result<*mut c_void, EVRInitError> {
    match version {
        "IVRChaperone_003" => Ok(&CHAPERONE_CXX_003 as *const _ as *mut _),
        "IVRChaperone_004" => Ok(&CHAPERONE_CXX_004 as *const _ as *mut _),
        _ => Err(VRInitError_Init_InterfaceNotFound),
    }
}
pub fn get_chaperone_fn_table(version: &str) -> Result<*mut c_void, EVRInitError> {
    match version {
        "IVRChaperone_003" => Ok(std::ptr::addr_of_mut!(CHAPERONE_FNTBL_003).cast()),
        "IVRChaperone_004" => Ok(std::ptr::addr_of_mut!(CHAPERONE_FNTBL_004).cast()),
        _ => Err(VRInitError_Init_InterfaceNotFound),
    }
}

pub fn get_applications_cxx(version: &str) -> Result<*mut c_void, EVRInitError> {
    match version {
        "IVRApplications_006" | "IVRApplications_007" => Ok(&APPS_CXX_007 as *const _ as *mut _),
        "IVRApplications_008" => Ok(&APPS_CXX_008 as *const _ as *mut _),
        _ => Err(VRInitError_Init_InterfaceNotFound),
    }
}
pub fn get_applications_fn_table(version: &str) -> Result<*mut c_void, EVRInitError> {
    match version {
        "IVRApplications_006" | "IVRApplications_007" => {
            Ok(std::ptr::addr_of_mut!(APPS_FNTBL_007).cast())
        }
        "IVRApplications_008" => Ok(std::ptr::addr_of_mut!(APPS_FNTBL_008).cast()),
        _ => Err(VRInitError_Init_InterfaceNotFound),
    }
}

pub fn get_overlay_cxx(version: &str) -> Result<*mut c_void, EVRInitError> {
    match version {
        "IVROverlay_024" | "IVROverlay_025" => Ok(&OVERLAY_CXX_025 as *const _ as *mut _),
        "IVROverlay_026" => Ok(&OVERLAY_CXX_026 as *const _ as *mut _),
        "IVROverlay_027" => Ok(&OVERLAY_CXX_027 as *const _ as *mut _),
        "IVROverlay_028" => Ok(&OVERLAY_CXX_028 as *const _ as *mut _),
        _ => Err(VRInitError_Init_InterfaceNotFound),
    }
}
pub fn get_overlay_fn_table(version: &str) -> Result<*mut c_void, EVRInitError> {
    match version {
        "IVROverlay_024" | "IVROverlay_025" => Ok(std::ptr::addr_of_mut!(OVERLAY_FNTBL_025).cast()),
        "IVROverlay_026" => Ok(std::ptr::addr_of_mut!(OVERLAY_FNTBL_026).cast()),
        "IVROverlay_027" => Ok(std::ptr::addr_of_mut!(OVERLAY_FNTBL_027).cast()),
        "IVROverlay_028" => Ok(std::ptr::addr_of_mut!(OVERLAY_FNTBL_028).cast()),
        _ => Err(VRInitError_Init_InterfaceNotFound),
    }
}

pub fn get_overlay_view_cxx(version: &str) -> Result<*mut c_void, EVRInitError> {
    match version {
        "IVROverlayView_003" => Ok(&OVERLAYVIEW_CXX_003 as *const _ as *mut _),
        _ => Err(VRInitError_Init_InterfaceNotFound),
    }
}
pub fn get_overlay_view_fn_table(version: &str) -> Result<*mut c_void, EVRInitError> {
    match version {
        "IVROverlayView_003" => Ok(std::ptr::addr_of_mut!(OVERLAYVIEW_FNTBL_003).cast()),
        _ => Err(VRInitError_Init_InterfaceNotFound),
    }
}

pub fn get_rendermodels_cxx(version: &str) -> Result<*mut c_void, EVRInitError> {
    match version {
        "IVRRenderModels_005" | "IVRRenderModels_006" => {
            Ok(&RENDERMODELS_CXX_006 as *const _ as *mut _)
        }
        _ => Err(VRInitError_Init_InterfaceNotFound),
    }
}
pub fn get_rendermodels_fn_table(version: &str) -> Result<*mut c_void, EVRInitError> {
    match version {
        "IVRRenderModels_005" | "IVRRenderModels_006" => {
            Ok(std::ptr::addr_of_mut!(RENDERMODELS_FNTBL_006).cast())
        }
        _ => Err(VRInitError_Init_InterfaceNotFound),
    }
}

pub fn get_extended_display_cxx() -> *mut c_void {
    &EXTDISPLAY_CXX_001 as *const _ as *mut _
}
pub fn get_extended_display_fn_table() -> *mut c_void {
    std::ptr::addr_of_mut!(EXTDISPLAY_FNTBL_001).cast()
}

pub fn get_screenshots_cxx() -> *mut c_void {
    &SCREENSHOTS_CXX_001 as *const _ as *mut _
}
pub fn get_screenshots_fn_table() -> *mut c_void {
    std::ptr::addr_of_mut!(SCREENSHOTS_FNTBL_001).cast()
}

#[cfg(test)]
mod tests {
    use std::ffi::CStr;

    use super::impls::*;
    use crate::abi::{
        k_EButton_Axis1, EVRApplicationType, RenderModel_ComponentState_t,
        VRComponentProperty_IsPressed, VRComponentProperty_IsTouched,
        VRComponentProperty_IsVisible, VRControllerState001_t, VRRenderModelError_InvalidArg,
        VRRenderModelError_None,
    };
    use crate::state::VrClientState;

    #[test]
    fn screenshots_are_exposed_and_fail_cleanly_without_a_capture_pipeline() {
        use crate::abi::{
            k_unScreenshotHandleInvalid, VRScreenshotError_None, VRScreenshotError_NotFound,
            VRScreenshotError_RequestFailed, VRScreenshotType_None,
        };
        use crate::interfaces::{get_generic_interface, is_supported_interface};

        assert!(is_supported_interface("IVRScreenshots_001"));
        assert!(is_supported_interface("FnTable:IVRScreenshots_001"));
        assert!(get_generic_interface("IVRScreenshots_001").is_ok_and(|p| !p.is_null()));
        assert!(get_generic_interface("FnTable:IVRScreenshots_001").is_ok_and(|p| !p.is_null()));

        let state = VrClientState::new(0 as EVRApplicationType);
        assert_eq!(
            HookScreenshot(&state, std::ptr::null(), 0),
            VRScreenshotError_None
        );

        let mut handle = 7;
        let err = RequestScreenshot(&state, &mut handle, 1, std::ptr::null(), std::ptr::null());
        assert_eq!(err, VRScreenshotError_RequestFailed);
        assert_eq!(handle, k_unScreenshotHandleInvalid);
        handle = 7;
        let err = TakeStereoScreenshot(&state, &mut handle, std::ptr::null(), std::ptr::null());
        assert_eq!(err, VRScreenshotError_RequestFailed);
        assert_eq!(handle, k_unScreenshotHandleInvalid);

        let mut perr = -1;
        assert_eq!(
            GetScreenshotPropertyType(&state, 1, &mut perr),
            VRScreenshotType_None
        );
        assert_eq!(perr, VRScreenshotError_NotFound);
        let mut buf = [b'x' as std::ffi::c_char; 8];
        perr = -1;
        assert_eq!(
            GetScreenshotPropertyFilename(&state, 1, 0, buf.as_mut_ptr(), 8, &mut perr),
            0
        );
        assert_eq!(perr, VRScreenshotError_NotFound);
        assert_eq!(buf[0], 0);
        assert_eq!(
            UpdateScreenshotProgress(&state, 1, 0.5),
            VRScreenshotError_None
        );
        assert_eq!(
            SubmitScreenshot(&state, 1, 1, std::ptr::null(), std::ptr::null()),
            VRScreenshotError_NotFound
        );
    }

    #[test]
    fn rendermodels_loads_frees_and_queries_components_safely() {
        let state = VrClientState::new(0 as EVRApplicationType);

        let mut model_ptr = std::ptr::null_mut();
        let err = LoadRenderModel_Async(
            &state,
            c"oculus_quest2_controller_left".as_ptr(),
            &mut model_ptr,
        );
        assert_eq!(err, VRRenderModelError_None);
        assert!(!model_ptr.is_null());
        // SAFETY: `model_ptr` was returned by `LoadRenderModel_Async` above.
        let diff_tex_id = unsafe {
            let model = *model_ptr;
            let vert_count = model.unVertexCount;
            let tri_count = model.unTriangleCount;
            let diff = model.diffuseTextureId;
            let combined = &crate::render_models::touch_plus(crate::actions_json::HandSide::Left)
                .unwrap()
                .combined_vertices;
            assert_eq!(vert_count as usize, combined.len());
            assert!(tri_count > 4000);
            assert_eq!(diff, crate::render_models::LEFT_TEXTURE_ID);
            assert!(!model.rVertexData.is_null());
            assert!(!model.rIndexData.is_null());
            diff
        };
        FreeRenderModel(&state, model_ptr);
        // Double-free and null must be safe no-ops.
        FreeRenderModel(&state, model_ptr);
        FreeRenderModel(&state, std::ptr::null_mut());

        let mut bad_ptr = std::ptr::null_mut();
        assert_eq!(
            LoadRenderModel_Async(&state, c"unknown_model".as_ptr(), &mut bad_ptr),
            VRRenderModelError_InvalidArg
        );
        assert!(bad_ptr.is_null());

        let mut tex_ptr = std::ptr::null_mut();
        assert_eq!(
            LoadTexture_Async(&state, diff_tex_id, &mut tex_ptr),
            VRRenderModelError_None
        );
        assert!(!tex_ptr.is_null());
        unsafe {
            let tex = *tex_ptr;
            assert_eq!((tex.unWidth, tex.unHeight), (512, 512));
            assert!(!tex.rubTextureMapData.is_null());
        }
        FreeTexture(&state, tex_ptr);
        FreeTexture(&state, tex_ptr);

        assert_eq!(
            GetComponentCount(&state, c"oculus_quest2_controller_left".as_ptr()),
            6
        );
        let mut buf = [0_i8; 64];
        let written = GetComponentName(
            &state,
            c"oculus_quest2_controller_left".as_ptr(),
            1,
            buf.as_mut_ptr(),
            buf.len() as u32,
        );
        assert!(written > 1);
        // SAFETY: `write_c_str_out` NUL-terminates `buf`.
        let comp = unsafe { CStr::from_ptr(buf.as_ptr()) }.to_str().unwrap();
        assert_eq!(comp, "trigger");
        assert!(RenderModelHasComponent(
            &state,
            c"oculus_quest2_controller_left".as_ptr(),
            c"trigger".as_ptr()
        ));

        let mut cs_out = RenderModel_ComponentState_t::default();
        let cs_in = VRControllerState001_t {
            unPacketNum: 1,
            ulButtonPressed: 1_u64 << k_EButton_Axis1,
            ulButtonTouched: 1_u64 << k_EButton_Axis1,
            ..Default::default()
        };
        assert!(GetComponentState(
            &state,
            c"oculus_quest2_controller_left".as_ptr(),
            c"trigger".as_ptr(),
            &cs_in,
            std::ptr::null(),
            &mut cs_out
        ));
        assert_ne!(cs_out.uProperties & VRComponentProperty_IsVisible, 0);
        assert_eq!(cs_out.uProperties & crate::abi::VRComponentProperty_IsStatic, 0);
        assert_ne!(cs_out.uProperties & VRComponentProperty_IsTouched, 0);
        assert_ne!(cs_out.uProperties & VRComponentProperty_IsPressed, 0);

        let mut body_out = RenderModel_ComponentState_t::default();
        assert!(GetComponentState(
            &state,
            c"oculus_quest2_controller_left".as_ptr(),
            c"body".as_ptr(),
            &cs_in,
            std::ptr::null(),
            &mut body_out
        ));
        assert_ne!(body_out.uProperties & crate::abi::VRComponentProperty_IsStatic, 0);
        assert!(RenderModelHasComponent(
            &state,
            c"oculus_quest2_controller_left".as_ptr(),
            c"button_grip".as_ptr()
        ));
    }

    #[test]
    fn overlay_and_overlay_view_and_compositor_fades_track_real_state() {
        use crate::abi::{
            HmdMatrix34_t, TrackingUniverseStanding, VROverlayError_InvalidHandle,
            VROverlayError_None, VROverlayError_UnknownOverlay, VROverlayView_t,
        };
        use crate::interfaces::{get_generic_interface, is_supported_interface};

        assert!(is_supported_interface("IVROverlayView_003"));
        assert!(get_generic_interface("IVROverlayView_003").is_ok());
        assert!(get_generic_interface("FnTable:IVROverlayView_003").is_ok());

        let state = VrClientState::new(0 as EVRApplicationType);
        state.fade_to_color(0.0, 0.1, 0.2, 0.3, 0.9, false);
        let c = state.current_fade_color(false);
        assert!((c.a - 0.9).abs() < 1e-5);
        state.fade_grid(0.0, true);
        assert!((state.current_grid_alpha() - 1.0).abs() < 1e-5);

        let mut h = 0_u64;
        assert_eq!(
            FindOverlay(&state, c"vrchat.loading".as_ptr(), &mut h),
            VROverlayError_UnknownOverlay
        );
        assert_eq!(
            CreateOverlay(
                &state,
                c"vrchat.loading".as_ptr(),
                c"Loading".as_ptr(),
                &mut h
            ),
            VROverlayError_None
        );
        assert_ne!(h, 0);
        let mut found = 0_u64;
        assert_eq!(
            FindOverlay(&state, c"vrchat.loading".as_ptr(), &mut found),
            VROverlayError_None
        );
        assert_eq!(found, h);

        let mut rgba = [255_u8; 4 * 4 * 4];
        assert_eq!(
            SetOverlayRaw(&state, h, rgba.as_mut_ptr().cast(), 4, 4, 4),
            VROverlayError_None
        );
        assert_eq!(ShowOverlay(&state, h), VROverlayError_None);
        assert!(IsOverlayVisible(&state, h));
        assert_eq!(SetOverlayAlpha(&state, h, 0.75), VROverlayError_None);
        assert_eq!(SetOverlayWidthInMeters(&state, h, 2.5), VROverlayError_None);
        let xform = HmdMatrix34_t {
            m: [
                [1.0, 0.0, 0.0, 0.0],
                [0.0, 1.0, 0.0, 1.5],
                [0.0, 0.0, 1.0, -2.0],
            ],
        };
        assert_eq!(
            SetOverlayTransformAbsolute(&state, h, TrackingUniverseStanding, &xform),
            VROverlayError_None
        );

        let mut tw = 0_u32;
        let mut th = 0_u32;
        assert_eq!(
            GetOverlayTextureSize(&state, h, &mut tw, &mut th),
            VROverlayError_None
        );
        assert_eq!((tw, th), (4, 4));

        assert!(IsViewingPermitted(&state, h));
        let mut view = VROverlayView_t::default();
        assert_eq!(
            AcquireOverlayView(
                &state,
                h,
                std::ptr::null_mut(),
                &mut view,
                std::mem::size_of::<VROverlayView_t>() as u32
            ),
            VROverlayError_None
        );
        assert_eq!(view.overlayHandle, h);
        assert_eq!(ReleaseOverlayView(&state, &mut view), VROverlayError_None);
        assert_eq!(view.overlayHandle, 0);

        assert_eq!(HideOverlay(&state, h), VROverlayError_None);
        assert!(!IsOverlayVisible(&state, h));
        assert_eq!(DestroyOverlay(&state, h), VROverlayError_None);
        assert_eq!(ShowOverlay(&state, h), VROverlayError_InvalidHandle);
    }
}
