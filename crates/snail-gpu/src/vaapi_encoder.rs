//! Direct zero-copy VA-API H.264 / HEVC hardware encoder (DRM_PRIME_2 surface export + BT.709 VUI).

use std::ffi::CString;
use std::os::fd::{FromRawFd, OwnedFd};
use std::path::Path;

use snail_codec::AccessUnitDependency;
use snail_core::{ClockDomain, FrameId, TimestampNs};

use crate::EncodedAccessUnit;

/// Supported hardware VA-API video codec families.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(i32)]
pub enum VaapiCodec {
    /// ISO/IEC 14496-10 H.264 / AVC (High -> Main -> CBP fallback).
    H264 = 0,
    /// ISO/IEC 23008-2 H.265 / HEVC Main Profile.
    Hevc = 1,
    /// AOMedia AV1 Main profile, 8-bit 4:2:0 (Streamers clips, RFC-0010).
    Av1 = 2,
}

/// Probes whether `render_node` exposes packed-header hardware VA-API encode
/// for `codec`.
pub fn supports_vaapi_codec(render_node: impl AsRef<Path>, codec: VaapiCodec) -> bool {
    #[cfg(not(snail_has_vaapi))]
    {
        let _ = (render_node, codec);
        false
    }
    #[cfg(snail_has_vaapi)]
    {
        let Ok(Some(path_str)) = Ok::<_, ()>(render_node.as_ref().to_str()) else {
            return false;
        };
        let Ok(node_c) = CString::new(path_str) else {
            return false;
        };
        // SAFETY: `node_c` is a valid NUL-terminated string.
        unsafe { ffi::snail_va_enc_supports_codec(node_c.as_ptr(), codec as i32) != 0 }
    }
}

#[derive(Debug)]
pub struct VaapiSurfaceDescriptor {
    pub dmabuf_fd: OwnedFd,
    pub width: u32,
    pub height: u32,
    pub aligned_width: u32,
    pub aligned_height: u32,
    pub object_size: u32,
    pub drm_modifier: u64,
    pub y_offset: u32,
    pub y_pitch: u32,
    pub uv_offset: u32,
    pub uv_pitch: u32,
}

#[cfg(snail_has_vaapi)]
mod ffi {
    use std::ffi::{c_char, c_int};

    #[repr(C)]
    pub struct SnailVaEnc {
        _opaque: [u8; 0],
    }

    #[repr(C)]
    #[derive(Default)]
    pub struct SnailVaSurfaceExport {
        pub dmabuf_fd: c_int,
        pub width: u32,
        pub height: u32,
        pub aligned_width: u32,
        pub aligned_height: u32,
        pub object_size: u32,
        pub drm_modifier: u64,
        pub y_offset: u32,
        pub y_pitch: u32,
        pub uv_offset: u32,
        pub uv_pitch: u32,
    }

    extern "C" {
        pub fn snail_va_enc_supports_codec(render_node: *const c_char, codec: c_int) -> c_int;

        #[allow(dead_code)]
        pub fn snail_va_enc_open(
            render_node: *const c_char,
            width: u32,
            height: u32,
            fps_num: u32,
            bitrate_bps: u32,
            ring_len: u32,
            out_enc: *mut *mut SnailVaEnc,
            err_buf: *mut c_char,
            err_cap: usize,
        ) -> c_int;

        pub fn snail_va_enc_open_with_codec(
            render_node: *const c_char,
            codec: c_int,
            width: u32,
            height: u32,
            fps_num: u32,
            bitrate_bps: u32,
            ring_len: u32,
            out_enc: *mut *mut SnailVaEnc,
            err_buf: *mut c_char,
            err_cap: usize,
        ) -> c_int;

        #[allow(dead_code)]
        pub fn snail_va_enc_reconfigure(
            enc: *mut SnailVaEnc,
            width: u32,
            height: u32,
            fps_num: u32,
            bitrate_bps: u32,
            ring_len: u32,
            err_buf: *mut c_char,
            err_cap: usize,
        ) -> c_int;

        pub fn snail_va_enc_reconfigure_with_codec(
            enc: *mut SnailVaEnc,
            codec: c_int,
            width: u32,
            height: u32,
            fps_num: u32,
            bitrate_bps: u32,
            ring_len: u32,
            err_buf: *mut c_char,
            err_cap: usize,
        ) -> c_int;

        pub fn snail_va_enc_set_bitrate(
            enc: *mut SnailVaEnc,
            bitrate_bps: u32,
            err_buf: *mut c_char,
            err_cap: usize,
        ) -> c_int;

        pub fn snail_va_enc_export_surface(
            enc: *const SnailVaEnc,
            index: u32,
            out_surface: *mut SnailVaSurfaceExport,
            err_buf: *mut c_char,
            err_cap: usize,
        ) -> c_int;

        pub fn snail_va_enc_profile_name(enc: *const SnailVaEnc) -> *const c_char;

        #[allow(dead_code)]
        pub fn snail_va_enc_encode_surface(
            enc: *mut SnailVaEnc,
            index: u32,
            idr_seq: u64,
            out_buf: *mut u8,
            out_cap: usize,
            out_len: *mut usize,
            err_buf: *mut c_char,
            err_cap: usize,
        ) -> c_int;

        pub fn snail_va_enc_encode_surface_gop(
            enc: *mut SnailVaEnc,
            index: u32,
            frame_seq: u64,
            allow_p: c_int,
            force_idr: c_int,
            out_buf: *mut u8,
            out_cap: usize,
            out_len: *mut usize,
            out_is_idr: *mut c_int,
            err_buf: *mut c_char,
            err_cap: usize,
        ) -> c_int;

        pub fn snail_va_enc_close(enc: *mut SnailVaEnc);
    }
}

/// Persistent direct VA-API hardware encoder operating on exported DRM_PRIME_2 surfaces.
pub struct VaapiDmaBufEncoder {
    #[cfg(snail_has_vaapi)]
    raw: *mut ffi::SnailVaEnc,
    codec: VaapiCodec,
    width: u32,
    height: u32,
    fps_num: u32,
    bitrate_bps: u32,
    ring_len: u32,
    scratch_au: Vec<u8>,
}

// SAFETY: SnailVaEnc owns an independent VADisplay/DRM fd serialized through `&mut self`.
unsafe impl Send for VaapiDmaBufEncoder {}

impl VaapiDmaBufEncoder {
    pub fn open(
        render_node: impl AsRef<Path>,
        width: u32,
        height: u32,
        fps_num: u32,
        bitrate_bps: u32,
        ring_len: u32,
    ) -> Result<Self, String> {
        Self::open_with_codec(
            render_node,
            VaapiCodec::H264,
            width,
            height,
            fps_num,
            bitrate_bps,
            ring_len,
        )
    }

    pub fn open_with_codec(
        render_node: impl AsRef<Path>,
        codec: VaapiCodec,
        width: u32,
        height: u32,
        fps_num: u32,
        bitrate_bps: u32,
        ring_len: u32,
    ) -> Result<Self, String> {
        #[cfg(not(snail_has_vaapi))]
        {
            let _ = (
                render_node,
                codec,
                width,
                height,
                fps_num,
                bitrate_bps,
                ring_len,
            );
            Err("VA-API support was not available at build time".into())
        }
        #[cfg(snail_has_vaapi)]
        {
            let node_c = CString::new(
                render_node
                    .as_ref()
                    .to_str()
                    .ok_or("non-UTF8 DRM render node path")?,
            )
            .map_err(|_| "render node path contains NUL")?;
            let mut raw = std::ptr::null_mut();
            let mut err = [0 as std::ffi::c_char; 256];
            // SAFETY: node_c, raw, and err are valid stack pointers with explicit capacities.
            let rc = unsafe {
                ffi::snail_va_enc_open_with_codec(
                    node_c.as_ptr(),
                    codec as i32,
                    width,
                    height,
                    fps_num,
                    bitrate_bps,
                    ring_len,
                    &mut raw,
                    err.as_mut_ptr(),
                    err.len(),
                )
            };
            if rc != 0 || raw.is_null() {
                return Err(c_err_string(&err));
            }
            let needed_scratch = (width as usize)
                .saturating_mul(height as usize)
                .saturating_mul(3)
                / 2
                + 262_144;
            Ok(Self {
                raw,
                codec,
                width,
                height,
                fps_num,
                bitrate_bps,
                ring_len,
                scratch_au: vec![0_u8; needed_scratch.max(1_024 * 1_024)],
            })
        }
    }

    pub fn codec(&self) -> VaapiCodec {
        self.codec
    }

    pub fn width(&self) -> u32 {
        self.width
    }

    pub fn height(&self) -> u32 {
        self.height
    }

    pub fn ring_len(&self) -> u32 {
        self.ring_len
    }

    pub fn fps_num(&self) -> u32 {
        self.fps_num
    }

    pub fn bitrate_bps(&self) -> u32 {
        self.bitrate_bps
    }

    /// Updates CBR/VBR bitrate dynamically without tearing down surfaces or GOP references.
    pub fn set_bitrate_bps(&mut self, bitrate_bps: u32) -> Result<(), String> {
        #[cfg(not(snail_has_vaapi))]
        {
            let _ = bitrate_bps;
            Err("VA-API support unavailable".into())
        }
        #[cfg(snail_has_vaapi)]
        {
            let mut err = [0 as std::ffi::c_char; 256];
            // SAFETY: self.raw is live; err is a valid 256-byte buffer.
            let rc = unsafe {
                ffi::snail_va_enc_set_bitrate(self.raw, bitrate_bps, err.as_mut_ptr(), err.len())
            };
            if rc != 0 {
                return Err(c_err_string(&err));
            }
            self.bitrate_bps = bitrate_bps;
            Ok(())
        }
    }

    /// Reallocates VA surfaces and encoder context cleanly on stream resolution/bitrate change.
    pub fn reconfigure(
        &mut self,
        width: u32,
        height: u32,
        fps_num: u32,
        bitrate_bps: u32,
    ) -> Result<(), String> {
        self.reconfigure_with_codec(self.codec, width, height, fps_num, bitrate_bps)
    }

    /// Reallocates VA surfaces and encoder context cleanly when codec, resolution, or fps changes.
    pub fn reconfigure_with_codec(
        &mut self,
        codec: VaapiCodec,
        width: u32,
        height: u32,
        fps_num: u32,
        bitrate_bps: u32,
    ) -> Result<(), String> {
        #[cfg(not(snail_has_vaapi))]
        {
            let _ = (codec, width, height, fps_num, bitrate_bps);
            Err("VA-API support unavailable".into())
        }
        #[cfg(snail_has_vaapi)]
        {
            let mut err = [0 as std::ffi::c_char; 256];
            // SAFETY: self.raw is live; err is writable 256-byte buffer.
            let rc = unsafe {
                ffi::snail_va_enc_reconfigure_with_codec(
                    self.raw,
                    codec as i32,
                    width,
                    height,
                    fps_num,
                    bitrate_bps,
                    self.ring_len,
                    err.as_mut_ptr(),
                    err.len(),
                )
            };
            if rc != 0 {
                return Err(c_err_string(&err));
            }
            self.codec = codec;
            self.width = width;
            self.height = height;
            self.fps_num = fps_num;
            self.bitrate_bps = bitrate_bps;
            let needed = (width as usize)
                .saturating_mul(height as usize)
                .saturating_mul(3)
                / 2
                + 262_144;
            if needed > self.scratch_au.len() {
                self.scratch_au.resize(needed, 0);
            }
            Ok(())
        }
    }

    /// Exports DRM_PRIME_2 descriptor + duplicated FD for direct Vulkan compute rendering.
    pub fn export_surface(&self, index: u32) -> Result<VaapiSurfaceDescriptor, String> {
        #[cfg(not(snail_has_vaapi))]
        {
            let _ = index;
            Err("VA-API support unavailable".into())
        }
        #[cfg(snail_has_vaapi)]
        {
            let mut out = ffi::SnailVaSurfaceExport::default();
            let mut err = [0 as std::ffi::c_char; 256];
            // SAFETY: self.raw is live, out and err are initialized stack storage.
            let rc = unsafe {
                ffi::snail_va_enc_export_surface(
                    self.raw,
                    index,
                    &mut out,
                    err.as_mut_ptr(),
                    err.len(),
                )
            };
            if rc != 0 || out.dmabuf_fd < 0 {
                return Err(c_err_string(&err));
            }
            // SAFETY: C returned an owned DRM PRIME fd exclusively for the caller.
            let dmabuf_fd = unsafe { OwnedFd::from_raw_fd(out.dmabuf_fd) };
            Ok(VaapiSurfaceDescriptor {
                dmabuf_fd,
                width: out.width,
                height: out.height,
                aligned_width: out.aligned_width,
                aligned_height: out.aligned_height,
                object_size: out.object_size,
                drm_modifier: out.drm_modifier,
                y_offset: out.y_offset,
                y_pitch: out.y_pitch,
                uv_offset: out.uv_offset,
                uv_pitch: out.uv_pitch,
            })
        }
    }

    /// Encodes the VA surface already written in VRAM by Vulkan (`All-IDR + BT.709 VUI`).
    pub fn profile_name(&self) -> &'static str {
        #[cfg(not(snail_has_vaapi))]
        {
            "unavailable"
        }
        #[cfg(snail_has_vaapi)]
        {
            // SAFETY: self.raw is initialized cleanly; returns a static C string literal.
            let ptr = unsafe { ffi::snail_va_enc_profile_name(self.raw) };
            if ptr.is_null() {
                "unknown"
            } else {
                // SAFETY: string literal lives for `'static`.
                unsafe { std::ffi::CStr::from_ptr(ptr) }
                    .to_str()
                    .unwrap_or("unknown")
            }
        }
    }

    pub fn encode_surface(
        &mut self,
        index: u32,
        frame_id: FrameId,
        source_time: TimestampNs,
    ) -> Result<EncodedAccessUnit, String> {
        self.encode_surface_gop(index, frame_id, source_time, false, true)
    }

    /// Encodes one DMA-BUF surface into either an IDR (`Independent`) or CABAC P-frame (`Reference`).
    pub fn encode_surface_gop(
        &mut self,
        index: u32,
        frame_id: FrameId,
        source_time: TimestampNs,
        allow_p: bool,
        force_idr: bool,
    ) -> Result<EncodedAccessUnit, String> {
        if frame_id.get() == 0 || source_time.domain() != ClockDomain::Pc {
            return Err("invalid FrameId or non-PC source_time for VA-API encode".into());
        }
        #[cfg(not(snail_has_vaapi))]
        {
            let _ = (index, allow_p, force_idr);
            Err("VA-API support unavailable".into())
        }
        #[cfg(snail_has_vaapi)]
        {
            let mut out_len = 0_usize;
            let mut is_idr = 1_i32;
            let mut err = [0 as std::ffi::c_char; 256];
            // SAFETY: scratch_au holds mutable out_cap bytes; out_len, is_idr, and err are valid.
            let rc = unsafe {
                ffi::snail_va_enc_encode_surface_gop(
                    self.raw,
                    index,
                    frame_id.get(),
                    i32::from(allow_p),
                    i32::from(force_idr),
                    self.scratch_au.as_mut_ptr(),
                    self.scratch_au.len(),
                    &mut out_len,
                    &mut is_idr,
                    err.as_mut_ptr(),
                    err.len(),
                )
            };
            if rc != 0 || out_len == 0 {
                return Err(c_err_string(&err));
            }
            let dependency = if is_idr != 0 {
                AccessUnitDependency::Independent
            } else {
                AccessUnitDependency::Reference
            };
            Ok(EncodedAccessUnit {
                frame_id,
                source_time,
                dependency,
                bytes: self.scratch_au[..out_len].to_vec(),
            })
        }
    }
}

impl Drop for VaapiDmaBufEncoder {
    fn drop(&mut self) {
        #[cfg(snail_has_vaapi)]
        if !self.raw.is_null() {
            // SAFETY: self.raw was allocated by snail_va_enc_open and closed exactly once here.
            unsafe {
                ffi::snail_va_enc_close(self.raw);
            }
            self.raw = std::ptr::null_mut();
        }
    }
}

#[cfg(snail_has_vaapi)]
fn c_err_string(buf: &[std::ffi::c_char]) -> String {
    // SAFETY: snprintf in C guarantees NUL termination within buf bounds.
    unsafe { std::ffi::CStr::from_ptr(buf.as_ptr()) }
        .to_string_lossy()
        .into_owned()
}
