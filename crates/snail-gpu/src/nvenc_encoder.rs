//! Direct zero-copy NVIDIA NVENC H.264 / HEVC hardware encoder (CUDA OPAQUE_FD interop + BT.709 VUI).

#[cfg(snail_has_nvenc)]
use std::os::fd::IntoRawFd;
use std::os::fd::OwnedFd;

#[cfg(snail_has_nvenc)]
use snail_codec::AccessUnitDependency;
use snail_core::{ClockDomain, FrameId, TimestampNs};

use crate::{EncodedAccessUnit, GpuDevice, VaapiCodec};

/// Probes whether `gpu` (matched by Vulkan physical device UUID) exposes
/// hardware NVENC encoding for `codec`.
pub fn supports_nvenc_codec(gpu: &GpuDevice, codec: VaapiCodec) -> bool {
    // The NVENC backend implements H.264 and HEVC only.
    if codec == VaapiCodec::Av1 {
        return false;
    }
    #[cfg(not(snail_has_nvenc))]
    {
        let _ = (gpu, codec);
        false
    }
    #[cfg(snail_has_nvenc)]
    {
        // SAFETY: `device_uuid` is a valid 16-byte buffer.
        unsafe { ffi::snail_nvenc_supports_codec(gpu.0.device_uuid.as_ptr(), codec as i32) != 0 }
    }
}

/// Probes whether CUDA device 0 on this host exposes hardware NVENC encoding for `codec`.
pub fn supports_any_nvenc_codec(codec: VaapiCodec) -> bool {
    if codec == VaapiCodec::Av1 {
        return false;
    }
    #[cfg(not(snail_has_nvenc))]
    {
        let _ = codec;
        false
    }
    #[cfg(snail_has_nvenc)]
    {
        // SAFETY: NULL `vk_uuid` selects CUDA device 0.
        unsafe { ffi::snail_nvenc_supports_codec(std::ptr::null(), codec as i32) != 0 }
    }
}

#[cfg(snail_has_nvenc)]
mod ffi {
    use std::ffi::{c_char, c_int};

    #[repr(C)]
    pub struct SnailNvEnc {
        _opaque: [u8; 0],
    }

    extern "C" {
        pub fn snail_nvenc_supports_codec(vk_uuid: *const u8, codec: c_int) -> c_int;

        pub fn snail_nvenc_open(
            vk_uuid: *const u8,
            codec: c_int,
            width: u32,
            height: u32,
            fps_num: u32,
            bitrate_bps: u32,
            ring_len: u32,
            out_enc: *mut *mut SnailNvEnc,
            err_buf: *mut c_char,
            err_cap: usize,
        ) -> c_int;

        pub fn snail_nvenc_register_slot(
            enc: *mut SnailNvEnc,
            index: u32,
            opaque_fd: c_int,
            mem_size: u64,
            buffer_bytes: u64,
            pitch: u32,
            dedicated: c_int,
            err_buf: *mut c_char,
            err_cap: usize,
        ) -> c_int;

        pub fn snail_nvenc_clear_slots(enc: *mut SnailNvEnc);

        pub fn snail_nvenc_set_bitrate(
            enc: *mut SnailNvEnc,
            bitrate_bps: u32,
            err_buf: *mut c_char,
            err_cap: usize,
        ) -> c_int;

        pub fn snail_nvenc_encode_slot_gop(
            enc: *mut SnailNvEnc,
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

        pub fn snail_nvenc_session_supports_codec(enc: *const SnailNvEnc, codec: c_int) -> c_int;
        pub fn snail_nvenc_profile_name(enc: *const SnailNvEnc) -> *const c_char;
        pub fn snail_nvenc_close(enc: *mut SnailNvEnc);
    }
}

/// Persistent direct NVENC hardware encoder operating on Vulkan-exported CUDA buffers.
pub struct NvencCudaEncoder {
    #[cfg(snail_has_nvenc)]
    raw: *mut ffi::SnailNvEnc,
    codec: VaapiCodec,
    width: u32,
    height: u32,
    fps_num: u32,
    bitrate_bps: u32,
    ring_len: u32,
    #[cfg(snail_has_nvenc)]
    scratch_au: Vec<u8>,
}

// SAFETY: SnailNvEnc owns its own CUcontext (pushed/popped per call) and is serialized via `&mut self`.
unsafe impl Send for NvencCudaEncoder {}

impl NvencCudaEncoder {
    pub fn open_with_codec(
        gpu: &GpuDevice,
        codec: VaapiCodec,
        width: u32,
        height: u32,
        fps_num: u32,
        bitrate_bps: u32,
        ring_len: u32,
    ) -> Result<Self, String> {
        if codec == VaapiCodec::Av1 {
            return Err("the NVENC backend does not encode AV1".into());
        }
        #[cfg(not(snail_has_nvenc))]
        {
            let _ = (gpu, codec, width, height, fps_num, bitrate_bps, ring_len);
            Err("NVENC support was not available at build time (missing ffnvcodec-headers)".into())
        }
        #[cfg(snail_has_nvenc)]
        {
            let mut raw = std::ptr::null_mut();
            let mut err = [0 as std::ffi::c_char; 256];
            // SAFETY: device_uuid, raw, and err are valid stack pointers.
            let rc = unsafe {
                ffi::snail_nvenc_open(
                    gpu.0.device_uuid.as_ptr(),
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

    pub fn fps_num(&self) -> u32 {
        self.fps_num
    }

    pub fn bitrate_bps(&self) -> u32 {
        self.bitrate_bps
    }

    pub fn ring_len(&self) -> u32 {
        self.ring_len
    }

    pub fn register_slot(
        &mut self,
        index: u32,
        opaque_fd: OwnedFd,
        mem_size: u64,
        buffer_bytes: u64,
        pitch: u32,
        dedicated: bool,
    ) -> Result<(), String> {
        #[cfg(not(snail_has_nvenc))]
        {
            let _ = (index, opaque_fd, mem_size, buffer_bytes, pitch, dedicated);
            Err("NVENC support unavailable".into())
        }
        #[cfg(snail_has_nvenc)]
        {
            let raw_fd = opaque_fd.into_raw_fd();
            let mut err = [0 as std::ffi::c_char; 256];
            // SAFETY: snail_nvenc_register_slot consumes `raw_fd` in all cases.
            let rc = unsafe {
                ffi::snail_nvenc_register_slot(
                    self.raw,
                    index,
                    raw_fd,
                    mem_size,
                    buffer_bytes,
                    pitch,
                    i32::from(dedicated),
                    err.as_mut_ptr(),
                    err.len(),
                )
            };
            if rc != 0 {
                return Err(c_err_string(&err));
            }
            Ok(())
        }
    }

    pub fn clear_slots(&mut self) {
        #[cfg(snail_has_nvenc)]
        if !self.raw.is_null() {
            // SAFETY: self.raw is live; caller quiesced GPU work.
            unsafe {
                ffi::snail_nvenc_clear_slots(self.raw);
            }
        }
    }

    pub fn set_bitrate_bps(&mut self, bitrate_bps: u32) -> Result<(), String> {
        #[cfg(not(snail_has_nvenc))]
        {
            let _ = bitrate_bps;
            Err("NVENC support unavailable".into())
        }
        #[cfg(snail_has_nvenc)]
        {
            let mut err = [0 as std::ffi::c_char; 256];
            // SAFETY: self.raw is live; err is a valid 256-byte buffer.
            let rc = unsafe {
                ffi::snail_nvenc_set_bitrate(self.raw, bitrate_bps, err.as_mut_ptr(), err.len())
            };
            if rc != 0 {
                return Err(c_err_string(&err));
            }
            self.bitrate_bps = bitrate_bps;
            Ok(())
        }
    }

    pub fn supports_codec(&self, codec: VaapiCodec) -> bool {
        if codec == VaapiCodec::Av1 {
            return false;
        }
        #[cfg(not(snail_has_nvenc))]
        {
            let _ = codec;
            false
        }
        #[cfg(snail_has_nvenc)]
        {
            // SAFETY: self.raw is live for the lifetime of `&self`.
            unsafe { ffi::snail_nvenc_session_supports_codec(self.raw, codec as i32) != 0 }
        }
    }

    pub fn profile_name(&self) -> &'static str {
        #[cfg(not(snail_has_nvenc))]
        {
            "unavailable"
        }
        #[cfg(snail_has_nvenc)]
        {
            // SAFETY: self.raw is live and returns a static C string literal.
            let ptr = unsafe { ffi::snail_nvenc_profile_name(self.raw) };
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

    pub fn encode_slot_gop(
        &mut self,
        index: u32,
        frame_id: FrameId,
        source_time: TimestampNs,
        allow_p: bool,
        force_idr: bool,
    ) -> Result<EncodedAccessUnit, String> {
        if frame_id.get() == 0 || source_time.domain() != ClockDomain::Pc {
            return Err("invalid FrameId or non-PC source_time for NVENC encode".into());
        }
        #[cfg(not(snail_has_nvenc))]
        {
            let _ = (index, allow_p, force_idr);
            Err("NVENC support unavailable".into())
        }
        #[cfg(snail_has_nvenc)]
        {
            let mut out_len = 0_usize;
            let mut is_idr = 1_i32;
            let mut err = [0 as std::ffi::c_char; 256];
            // SAFETY: scratch_au holds out_cap writable bytes; pointers are valid.
            let rc = unsafe {
                ffi::snail_nvenc_encode_slot_gop(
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

impl Drop for NvencCudaEncoder {
    fn drop(&mut self) {
        #[cfg(snail_has_nvenc)]
        if !self.raw.is_null() {
            // SAFETY: self.raw was allocated by snail_nvenc_open and closed once here.
            unsafe {
                ffi::snail_nvenc_close(self.raw);
            }
            self.raw = std::ptr::null_mut();
        }
    }
}

#[cfg(snail_has_nvenc)]
fn c_err_string(buf: &[std::ffi::c_char]) -> String {
    // SAFETY: snprintf in C guarantees NUL termination within buf bounds.
    unsafe { std::ffi::CStr::from_ptr(buf.as_ptr()) }
        .to_string_lossy()
        .into_owned()
}
