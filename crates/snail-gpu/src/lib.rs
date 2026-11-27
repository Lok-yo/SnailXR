#![doc = include_str!("../README.md")]

#[cfg(not(target_os = "linux"))]
compile_error!("snail-gpu currently supports Linux hosts only");

mod capture;
mod device;
pub mod dmabuf;
mod encoder;
mod live_encoder;
mod luma_readback;
mod motion;
pub mod nvenc_encoder;
pub mod sampling;
mod scene;
pub mod spectator;
pub mod vaapi_encoder;

pub use dmabuf::{
    import_dmabuf_image, supports_zero_copy_codec, CompositedEncodeTimings, CompositorRenderParams,
    DesktopCompose, DesktopCursor, DynamicSbsNv12Pipeline, EncodeBackendKind, ExportedDmaBufRgba,
    ExternalDmaBufPlaneDesc, ImportedDmaBufImage, NvencNv12Target, OverlayRenderQuad,
    VaapiNv12Target, ZeroCopyVaapiSession, ZeroCopyVideoSession,
};
pub use nvenc_encoder::{supports_any_nvenc_codec, supports_nvenc_codec, NvencCudaEncoder};
pub use sampling::{
    luma_edge_contrast_score, I420Frame, I420Geometry, I420Resampler, ResampleQuality,
    SamplingError, SamplingStats,
};
pub use vaapi_encoder::{
    supports_vaapi_codec, VaapiCodec, VaapiDmaBufEncoder, VaapiSurfaceDescriptor,
};

mod staging;

pub use capture::{CapturePool, CaptureReport, CapturedEye, SubmitResult};
pub use device::{scanout_vk_format, select_hardware, GpuDevice, GpuError, GpuImage};
pub use encoder::{
    encode_finite_avc, verify_avc_bt709_vui, verify_finite_avc_decode, EncodedAccessUnit,
    EncoderFrame, EncoderReport, HardwareAvcBackend,
};
pub use live_encoder::{StreamingAvcEncoder, StreamingEncoderReport};
pub use motion::{GpuMotionEstimator, GpuMotionTiming};
pub use scene::{CalibrationScene, SceneEye};
pub use spectator::{
    camera_to_eye, quat_to_matrix, spectator_fov, SpectatorRenderer, SpectatorView,
    SPECTATOR_CANVAS_SLOTS, SPECTATOR_FOV_ZOOM,
};
pub use staging::{rgba_stereo_to_nv12, StagingError};

/// Maximum laboratory image storage, before bounded slot duplication.
pub const MAX_RGBA_BYTES: usize = 16 * 1024 * 1024;
