//! Bounded OpenVR overlay store (`IVROverlay` + `IVROverlayView_003`) and transform math.

use std::collections::HashMap;
use std::fs;
use std::path::Path;

use snail_local_ipc::{
    OverlayLayerMsg, MAX_COMPOSITOR_OVERLAY_SLOTS, MAX_RAW_UPLOAD_BYTES, MAX_RAW_UPLOAD_DIM,
    OVERLAY_TRANSFORM_ABSOLUTE_SEATED, OVERLAY_TRANSFORM_ABSOLUTE_STANDING,
    OVERLAY_TRANSFORM_HEAD_RELATIVE, OVERLAY_TRANSFORM_LEFT_CONTROLLER,
    OVERLAY_TRANSFORM_RIGHT_CONTROLLER,
};

use crate::abi::*;
use crate::actions_json::resolve_manifest_path;

pub const MAX_OVERLAYS: usize = 32;
pub const AUX_OWNER_SKYBOX_BASE: u64 = 10;
pub const AUX_OWNER_OVERLAY_BASE: u64 = 100;
const RAW_IMAGE_ID_FLAG: u64 = 1_u64 << 63;

#[derive(Clone, Debug)]
pub enum OverlayTransform {
    Absolute {
        origin: ETrackingUniverseOrigin,
        matrix: HmdMatrix34_t,
    },
    TrackedDeviceRelative {
        device: TrackedDeviceIndex_t,
        matrix: HmdMatrix34_t,
    },
    TrackedDeviceComponent {
        device: TrackedDeviceIndex_t,
        component: String,
    },
    OverlayRelative {
        parent: VROverlayHandle_t,
        matrix: HmdMatrix34_t,
    },
    Cursor {
        hotspot: HmdVector2_t,
    },
    Subview {
        x: f32,
        y: f32,
    },
}

#[derive(Clone, Copy, Debug)]
pub struct SavedVulkanTex {
    pub image: u64,
    pub device: usize,
    pub physical_device: usize,
    pub instance: usize,
    pub queue: usize,
    pub queue_family_index: u32,
    pub width: u32,
    pub height: u32,
    pub format: u32,
    pub sample_count: u32,
}

impl SavedVulkanTex {
    pub fn from_abi(tex: &VRVulkanTextureData_t) -> Self {
        Self {
            image: tex.m_nImage,
            device: tex.m_pDevice as usize,
            physical_device: tex.m_pPhysicalDevice as usize,
            instance: tex.m_pInstance as usize,
            queue: tex.m_pQueue as usize,
            queue_family_index: tex.m_nQueueFamilyIndex,
            width: tex.m_nWidth,
            height: tex.m_nHeight,
            format: tex.m_nFormat,
            sample_count: tex.m_nSampleCount,
        }
    }

    pub fn to_abi(self) -> VRVulkanTextureData_t {
        VRVulkanTextureData_t {
            m_nImage: self.image,
            m_pDevice: self.device as *mut std::ffi::c_void,
            m_pPhysicalDevice: self.physical_device as *mut std::ffi::c_void,
            m_pInstance: self.instance as *mut std::ffi::c_void,
            m_pQueue: self.queue as *mut std::ffi::c_void,
            m_nQueueFamilyIndex: self.queue_family_index,
            m_nWidth: self.width,
            m_nHeight: self.height,
            m_nFormat: self.format,
            m_nSampleCount: self.sample_count,
        }
    }
}

#[derive(Clone, Debug)]
pub struct OverlayRecord {
    pub handle: VROverlayHandle_t,
    pub parent: VROverlayHandle_t,
    pub key: String,
    pub name: String,
    pub visible: bool,
    pub flags: u32,
    pub rendering_pid: u32,
    pub color: [f32; 3],
    pub alpha: f32,
    pub texel_aspect: f32,
    pub sort_order: u32,
    pub width_meters: f32,
    pub curvature: f32,
    pub pre_curve_pitch: f32,
    pub color_space: EColorSpace,
    pub tex_bounds: VRTextureBounds_t,
    pub transform: OverlayTransform,
    pub input_method: VROverlayInputMethod,
    pub mouse_scale: HmdVector2_t,
    pub image_id: Option<u64>,
    pub tex_width: u32,
    pub tex_height: u32,
    pub api_type: ETextureType,
    pub native_vulkan: Option<SavedVulkanTex>,
    pub view_ref_count: u32,
}

impl OverlayRecord {
    fn new(
        handle: VROverlayHandle_t,
        parent: VROverlayHandle_t,
        key: String,
        name: String,
    ) -> Self {
        let identity = HmdMatrix34_t {
            m: [
                [1.0, 0.0, 0.0, 0.0],
                [0.0, 1.0, 0.0, 1.4],
                [0.0, 0.0, 1.0, -1.5],
            ],
        };
        Self {
            handle,
            parent,
            key,
            name,
            visible: false,
            flags: 0,
            rendering_pid: std::process::id(),
            color: [1.0, 1.0, 1.0],
            alpha: 1.0,
            texel_aspect: 1.0,
            sort_order: 0,
            width_meters: 1.0,
            curvature: 0.0,
            pre_curve_pitch: 0.0,
            color_space: ColorSpace_Auto,
            tex_bounds: VRTextureBounds_t {
                uMin: 0.0,
                vMin: 0.0,
                uMax: 1.0,
                vMax: 1.0,
            },
            transform: OverlayTransform::Absolute {
                origin: TrackingUniverseStanding,
                matrix: identity,
            },
            input_method: 0,
            mouse_scale: HmdVector2_t { v: [1.0, 1.0] },
            image_id: None,
            tex_width: 0,
            tex_height: 0,
            api_type: TextureType_Invalid,
            native_vulkan: None,
            view_ref_count: 0,
        }
    }

    pub fn transform_type(&self) -> VROverlayTransformType {
        match &self.transform {
            OverlayTransform::Absolute { .. } => VROverlayTransform_Absolute,
            OverlayTransform::TrackedDeviceRelative { .. } => {
                VROverlayTransform_TrackedDeviceRelative
            }
            OverlayTransform::TrackedDeviceComponent { .. } => VROverlayTransform_TrackedComponent,
            OverlayTransform::OverlayRelative { .. } => VROverlayTransform_Invalid,
            OverlayTransform::Cursor { .. } => VROverlayTransform_Cursor,
            OverlayTransform::Subview { .. } => VROverlayTransform_Subview,
        }
    }
}

/// Converts a row-major rigid `HmdMatrix34_t` into `(translation, normalized unit quat [x,y,z,w])`.
pub fn matrix34_to_pos_quat(m: &HmdMatrix34_t) -> ([f32; 3], [f32; 4]) {
    let pos = [
        if m.m[0][3].is_finite() {
            m.m[0][3]
        } else {
            0.0
        },
        if m.m[1][3].is_finite() {
            m.m[1][3]
        } else {
            0.0
        },
        if m.m[2][3].is_finite() {
            m.m[2][3]
        } else {
            0.0
        },
    ];
    let r00 = m.m[0][0];
    let r01 = m.m[0][1];
    let r02 = m.m[0][2];
    let r10 = m.m[1][0];
    let r11 = m.m[1][1];
    let r12 = m.m[1][2];
    let r20 = m.m[2][0];
    let r21 = m.m[2][1];
    let r22 = m.m[2][2];

    let trace = r00 + r11 + r22;
    let (mut x, mut y, mut z, mut w) = if trace > 0.0 {
        let s = (trace + 1.0).sqrt() * 2.0;
        ((r21 - r12) / s, (r02 - r20) / s, (r10 - r01) / s, 0.25 * s)
    } else if r00 > r11 && r00 > r22 {
        let s = (1.0 + r00 - r11 - r22).max(1e-6).sqrt() * 2.0;
        (0.25 * s, (r01 + r10) / s, (r02 + r20) / s, (r21 - r12) / s)
    } else if r11 > r22 {
        let s = (1.0 + r11 - r00 - r22).max(1e-6).sqrt() * 2.0;
        ((r01 + r10) / s, 0.25 * s, (r12 + r21) / s, (r02 - r20) / s)
    } else {
        let s = (1.0 + r22 - r00 - r11).max(1e-6).sqrt() * 2.0;
        ((r02 + r20) / s, (r12 + r21) / s, 0.25 * s, (r10 - r01) / s)
    };

    let norm = (x * x + y * y + z * z + w * w).sqrt();
    if !norm.is_finite() || norm < 1e-5 {
        return (pos, [0.0, 0.0, 0.0, 1.0]);
    }
    x /= norm;
    y /= norm;
    z /= norm;
    w /= norm;
    (pos, [x, y, z, w])
}

/// Decodes uncompressed 24/32-bit TGA or BMP images into top-down RGBA8 bytes.
pub fn load_overlay_image_rgba(raw_path: &Path) -> Result<(u32, u32, Vec<u8>), EVROverlayError> {
    let resolved = resolve_manifest_path(raw_path);
    let bytes = fs::read(&resolved).map_err(|_| VROverlayError_UnableToLoadFile)?;
    if bytes.len() > MAX_RAW_UPLOAD_BYTES as usize {
        return Err(VROverlayError_UnableToLoadFile);
    }
    if let Some(decoded) = decode_bmp_rgba(&bytes).or_else(|| decode_tga_rgba(&bytes)) {
        return Ok(decoded);
    }
    Err(VROverlayError_UnableToLoadFile)
}

fn decode_bmp_rgba(bytes: &[u8]) -> Option<(u32, u32, Vec<u8>)> {
    if bytes.len() < 54 || &bytes[0..2] != b"BM" {
        return None;
    }
    let pixel_offset = u32::from_le_bytes(bytes[10..14].try_into().ok()?) as usize;
    let dib_size = u32::from_le_bytes(bytes[14..18].try_into().ok()?);
    if dib_size < 40 {
        return None;
    }
    let w_i = i32::from_le_bytes(bytes[18..22].try_into().ok()?);
    let h_i = i32::from_le_bytes(bytes[22..26].try_into().ok()?);
    let bpp = u16::from_le_bytes(bytes[28..30].try_into().ok()?);
    let compression = u32::from_le_bytes(bytes[30..34].try_into().ok()?);
    if w_i <= 0 || h_i == 0 || !matches!(bpp, 24 | 32) || compression != 0 {
        return None;
    }
    let width = w_i as u32;
    let top_down = h_i < 0;
    let height = h_i.unsigned_abs();
    if width > MAX_RAW_UPLOAD_DIM || height > MAX_RAW_UPLOAD_DIM {
        return None;
    }
    let row_bytes = (width as usize).checked_mul(usize::from(bpp) / 8)?;
    let row_stride = (row_bytes + 3) & !3;
    let total = pixel_offset.checked_add(row_stride.checked_mul(height as usize)?)?;
    if bytes.len() < total {
        return None;
    }
    let mut out = vec![255_u8; (width as usize) * (height as usize) * 4];
    let step = usize::from(bpp) / 8;
    for y in 0..height as usize {
        let src_y = if top_down {
            y
        } else {
            (height as usize) - 1 - y
        };
        let src_row = &bytes[pixel_offset + src_y * row_stride..];
        let dst_row = &mut out[y * (width as usize) * 4..];
        for x in 0..width as usize {
            let s = &src_row[x * step..];
            let d = &mut dst_row[x * 4..];
            d[0] = s[2];
            d[1] = s[1];
            d[2] = s[0];
            d[3] = if step == 4 { s[3] } else { 255 };
        }
    }
    Some((width, height, out))
}

fn decode_tga_rgba(bytes: &[u8]) -> Option<(u32, u32, Vec<u8>)> {
    if bytes.len() < 18 || bytes[1] != 0 || bytes[2] != 2 {
        return None;
    }
    let id_len = usize::from(bytes[0]);
    let width = u32::from(u16::from_le_bytes([bytes[12], bytes[13]]));
    let height = u32::from(u16::from_le_bytes([bytes[14], bytes[15]]));
    let bpp = bytes[16];
    let top_origin = (bytes[17] & 0x20) != 0;
    if width == 0
        || height == 0
        || width > MAX_RAW_UPLOAD_DIM
        || height > MAX_RAW_UPLOAD_DIM
        || !matches!(bpp, 24 | 32)
    {
        return None;
    }
    let step = usize::from(bpp / 8);
    let start = 18_usize.checked_add(id_len)?;
    let total = start.checked_add(
        (width as usize)
            .checked_mul(height as usize)?
            .checked_mul(step)?,
    )?;
    if bytes.len() < total {
        return None;
    }
    let mut out = vec![255_u8; (width as usize) * (height as usize) * 4];
    for y in 0..height as usize {
        let src_y = if top_origin {
            y
        } else {
            (height as usize) - 1 - y
        };
        let src_row = &bytes[start + src_y * (width as usize) * step..];
        let dst_row = &mut out[y * (width as usize) * 4..];
        for x in 0..width as usize {
            let s = &src_row[x * step..];
            let d = &mut dst_row[x * 4..];
            d[0] = s[2];
            d[1] = s[1];
            d[2] = s[0];
            d[3] = if step == 4 { s[3] } else { 255 };
        }
    }
    Some((width, height, out))
}

pub struct OverlayStore {
    next_handle: u64,
    next_raw_seq: u64,
    by_handle: HashMap<VROverlayHandle_t, OverlayRecord>,
    by_key: HashMap<String, VROverlayHandle_t>,
}

impl Default for OverlayStore {
    fn default() -> Self {
        Self::new()
    }
}

impl OverlayStore {
    pub fn new() -> Self {
        Self {
            next_handle: 1,
            next_raw_seq: 1,
            by_handle: HashMap::new(),
            by_key: HashMap::new(),
        }
    }

    pub fn alloc_raw_image_id(&mut self) -> u64 {
        let id = RAW_IMAGE_ID_FLAG | self.next_raw_seq;
        self.next_raw_seq = self.next_raw_seq.wrapping_add(1).max(1);
        id
    }

    pub fn create(
        &mut self,
        parent: VROverlayHandle_t,
        key: &str,
        name: &str,
    ) -> Result<VROverlayHandle_t, EVROverlayError> {
        if key.is_empty() {
            return Err(VROverlayError_InvalidParameter);
        }
        if key.len() > 128 {
            return Err(VROverlayError_InvalidParameter);
        }
        if self.by_key.contains_key(key) {
            return Err(VROverlayError_KeyInUse);
        }
        if self.by_handle.len() >= MAX_OVERLAYS {
            return Err(VROverlayError_OverlayLimitExceeded);
        }
        if parent != K_INVALID_OVERLAY_HANDLE && !self.by_handle.contains_key(&parent) {
            return Err(VROverlayError_InvalidHandle);
        }
        let h = self.next_handle;
        self.next_handle = self.next_handle.wrapping_add(1).max(1);
        let rec = OverlayRecord::new(h, parent, key.to_owned(), name.to_owned());
        self.by_key.insert(key.to_owned(), h);
        self.by_handle.insert(h, rec);
        Ok(h)
    }

    pub fn find(&self, key: &str) -> Option<VROverlayHandle_t> {
        self.by_key.get(key).copied()
    }

    pub fn get(&self, handle: VROverlayHandle_t) -> Result<&OverlayRecord, EVROverlayError> {
        self.by_handle
            .get(&handle)
            .ok_or(VROverlayError_InvalidHandle)
    }

    pub fn get_mut(
        &mut self,
        handle: VROverlayHandle_t,
    ) -> Result<&mut OverlayRecord, EVROverlayError> {
        self.by_handle
            .get_mut(&handle)
            .ok_or(VROverlayError_InvalidHandle)
    }

    pub fn destroy(&mut self, handle: VROverlayHandle_t) -> Result<Option<u64>, EVROverlayError> {
        let Some(removed) = self.by_handle.remove(&handle) else {
            return Err(VROverlayError_InvalidHandle);
        };
        self.by_key.remove(&removed.key);
        Ok(removed.image_id)
    }

    pub fn active_layer_messages(&self) -> [OverlayLayerMsg; MAX_COMPOSITOR_OVERLAY_SLOTS] {
        let mut active: Vec<&OverlayRecord> = self
            .by_handle
            .values()
            .filter(|ov| {
                ov.visible
                    && ov.image_id.is_some_and(|id| id != 0)
                    && ov.alpha > 0.001
                    && ov.width_meters > 0.0
            })
            .collect();
        active.sort_by_key(|ov| (ov.sort_order, ov.handle));

        let empty_msg = OverlayLayerMsg {
            slot: 0,
            visible: false,
            transform_mode: OVERLAY_TRANSFORM_ABSOLUTE_STANDING,
            image_id: 0,
            sort_order: 0,
            width_meters: 1.0,
            color_rgba: [1.0, 1.0, 1.0, 0.0],
            uv_bounds: [0.0, 0.0, 1.0, 1.0],
            position: [0.0, 0.0, -1.5],
            orientation: [0.0, 0.0, 0.0, 1.0],
            texel_aspect: 1.0,
            flags: 0,
        };
        let mut out = [empty_msg; MAX_COMPOSITOR_OVERLAY_SLOTS];
        for (slot_idx, slot) in out.iter_mut().enumerate() {
            slot.slot = slot_idx as u8;
            let Some(ov) = active.get(slot_idx) else {
                continue;
            };
            let (mode, pos, quat) = self.resolve_transform_for_msg(ov);
            let tex_aspect = if ov.tex_width > 0 && ov.tex_height > 0 {
                (ov.tex_height as f32 / ov.tex_width as f32) / ov.texel_aspect.max(0.05)
            } else {
                1.0 / ov.texel_aspect.max(0.05)
            };
            *slot = OverlayLayerMsg {
                slot: slot_idx as u8,
                visible: true,
                transform_mode: mode,
                image_id: ov.image_id.unwrap_or(0),
                sort_order: ov.sort_order,
                width_meters: ov.width_meters.max(0.01),
                color_rgba: [
                    ov.color[0],
                    ov.color[1],
                    ov.color[2],
                    ov.alpha.clamp(0.0, 1.0),
                ],
                uv_bounds: [
                    ov.tex_bounds.uMin,
                    ov.tex_bounds.vMin,
                    ov.tex_bounds.uMax,
                    ov.tex_bounds.vMax,
                ],
                position: pos,
                orientation: quat,
                texel_aspect: tex_aspect.clamp(0.05, 20.0),
                flags: ov.flags,
            };
        }
        out
    }

    fn resolve_transform_for_msg(&self, ov: &OverlayRecord) -> (u8, [f32; 3], [f32; 4]) {
        match &ov.transform {
            OverlayTransform::Absolute { origin, matrix } => {
                let (pos, quat) = matrix34_to_pos_quat(matrix);
                let mode = if *origin == TrackingUniverseSeated {
                    OVERLAY_TRANSFORM_ABSOLUTE_SEATED
                } else {
                    OVERLAY_TRANSFORM_ABSOLUTE_STANDING
                };
                (mode, pos, quat)
            }
            OverlayTransform::TrackedDeviceRelative { device, matrix } => {
                let (pos, quat) = matrix34_to_pos_quat(matrix);
                let mode = match *device {
                    K_TRACKED_DEVICE_INDEX_HMD => OVERLAY_TRANSFORM_HEAD_RELATIVE,
                    1 => OVERLAY_TRANSFORM_LEFT_CONTROLLER,
                    2 => OVERLAY_TRANSFORM_RIGHT_CONTROLLER,
                    _ => OVERLAY_TRANSFORM_ABSOLUTE_STANDING,
                };
                (mode, pos, quat)
            }
            OverlayTransform::OverlayRelative { parent, matrix } => {
                if let Some(p) = self.by_handle.get(parent) {
                    let (mode, _, _) = self.resolve_transform_for_msg(p);
                    let (pos, quat) = matrix34_to_pos_quat(matrix);
                    (mode, pos, quat)
                } else {
                    let (pos, quat) = matrix34_to_pos_quat(matrix);
                    (OVERLAY_TRANSFORM_ABSOLUTE_STANDING, pos, quat)
                }
            }
            _ => (
                OVERLAY_TRANSFORM_HEAD_RELATIVE,
                [0.0, 0.0, -1.5],
                [0.0, 0.0, 0.0, 1.0],
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overlay_store_lifecycle_sorting_and_matrix34_conversion() {
        let mut store = OverlayStore::new();
        let h1 = store.create(0, "vrchat.loading", "Loading Card").unwrap();
        let h2 = store.create(0, "vrchat.badge", "World Icon").unwrap();
        assert_eq!(store.find("vrchat.loading"), Some(h1));
        assert_eq!(
            store.create(0, "vrchat.loading", "dup"),
            Err(VROverlayError_KeyInUse)
        );

        let raw_id1 = store.alloc_raw_image_id();
        let ov1 = store.get_mut(h1).unwrap();
        ov1.sort_order = 20;
        ov1.visible = true;
        ov1.image_id = Some(raw_id1);
        ov1.tex_width = 1024;
        ov1.tex_height = 512;
        ov1.width_meters = 2.0;

        let ov2 = store.get_mut(h2).unwrap();
        ov2.sort_order = 5;
        ov2.visible = true;
        ov2.image_id = Some(42);
        ov2.tex_width = 256;
        ov2.tex_height = 256;
        ov2.transform = OverlayTransform::TrackedDeviceRelative {
            device: K_TRACKED_DEVICE_INDEX_HMD,
            matrix: HmdMatrix34_t {
                m: [
                    [1.0, 0.0, 0.0, 0.1],
                    [0.0, 1.0, 0.0, 0.2],
                    [0.0, 0.0, 1.0, -1.2],
                ],
            },
        };

        let layers = store.active_layer_messages();
        assert!(layers[0].visible && layers[1].visible);
        assert!(!layers[2].visible);
        assert_eq!(layers[0].sort_order, 5);
        assert_eq!(layers[0].transform_mode, OVERLAY_TRANSFORM_HEAD_RELATIVE);
        assert_eq!(layers[0].position, [0.1, 0.2, -1.2]);
        assert_eq!(layers[1].sort_order, 20);
        assert!((layers[1].texel_aspect - 0.5).abs() < 1e-5);

        let (_, quat) = matrix34_to_pos_quat(&HmdMatrix34_t {
            m: [
                [0.0, 0.0, 1.0, 0.0],
                [0.0, 1.0, 0.0, 0.0],
                [-1.0, 0.0, 0.0, 0.0],
            ],
        });
        let qnorm: f32 = quat.iter().map(|v| v * v).sum();
        assert!((qnorm - 1.0).abs() < 1e-4);

        let released = store.destroy(h1).unwrap();
        assert!(released.is_some());
        assert_eq!(store.find("vrchat.loading"), None);
    }

    #[test]
    fn tga_32bit_bottom_up_decodes_to_top_down_rgba() {
        let mut tga = vec![0_u8; 18 + 2 * 4];
        tga[2] = 2; // uncompressed true-color
        tga[12..14].copy_from_slice(&2_u16.to_le_bytes()); // w=2
        tga[14..16].copy_from_slice(&1_u16.to_le_bytes()); // h=1
        tga[16] = 32;
        // BGRA pixels
        tga[18..22].copy_from_slice(&[10, 20, 30, 255]);
        tga[22..26].copy_from_slice(&[40, 50, 60, 128]);
        let uniq = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!("snail_ov_{uniq}.tga"));
        fs::write(&path, &tga).unwrap();
        let (w, h, rgba) = load_overlay_image_rgba(&path).unwrap();
        let _ = fs::remove_file(&path);
        assert_eq!((w, h), (2, 1));
        assert_eq!(rgba, vec![30, 20, 10, 255, 60, 50, 40, 128]);
    }
}
