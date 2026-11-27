#![doc = include_str!("../README.md")]

mod desktop;
#[cfg(any(target_os = "android", test))]
mod goo_pipeline;
mod overlay;
mod projection;
mod sequencing;
#[cfg(any(target_os = "android", test))]
mod ssw_warp;
pub use desktop::{
    desktop_anchor, desktop_shape, fade_scale, DesktopLayout, DesktopShape, DESKTOP_DISTANCE_RANGE,
    DESKTOP_FADE, DESKTOP_WIDTH_RANGE,
};
pub use overlay::{
    copy_overlay_pixels, goo_quad_is_submittable, quad_color_scale, quad_is_submittable,
    quad_should_submit, ContentBrightness, DisplayRefresh, GooLayerSpec, GooQuad, GooUniforms,
    NativeWindow, NoOverlay, OverlayClient, OverlayFrameInput, OverlayFrameOutput, OverlayImage,
    OverlayLayerSpec, OverlayQuad, RigidPose, SurfaceLayerRequest, MAX_GOO_LAYERS,
    MAX_OVERLAY_EXTENT, MAX_OVERLAY_LAYERS, MIN_OPAQUE_FALLBACK_OPACITY,
};
pub use projection::DecodedStereoProjection;
#[cfg(any(target_os = "android", test))]
mod synthetic;
#[cfg(any(target_os = "android", test))]
mod time_conversion;
#[cfg(any(target_os = "android", test))]
mod tracking;

pub use sequencing::{
    FrameOrderError, FrameSequencer, FrameStage, SessionCommand, SessionLifecycle, SessionSignal,
};
#[cfg(any(target_os = "android", test))]
pub use synthetic::{FrameSelectionTime, SswWarp, SyntheticFrame, SyntheticFrameInput};

#[cfg(target_os = "android")]
pub(crate) use time_conversion::timespec_parts_to_nanos;

#[cfg(target_os = "android")]
mod android;

#[cfg(target_os = "android")]
pub use android::{
    android_surface_swapchain_supported, headset_monotonic_now, run_android,
    run_android_with_pcvr_controls, run_android_with_tracking,
    run_android_with_tracking_and_synthetic,
    run_android_with_tracking_and_synthetic_and_vulkan_probe,
    run_android_with_tracking_synthetic_and_live_vulkan, AndroidHardwareBufferFormatReport,
    AndroidHardwareBufferImageInfo, AndroidHardwareBufferImportReport, AndroidHardwareBufferSample,
    AndroidHardwareBufferSampleReport, AndroidVulkanLivePhase, AndroidVulkanProbeContext,
    BootstrapError, BootstrapReport, TrackingPublication,
};

#[cfg(any(target_os = "android", test))]
fn plausible_raw_converted_sample(rgba: [f32; 4]) -> bool {
    rgba[..3]
        .iter()
        .all(|component| component.is_finite() && (-4.0..=4.0).contains(component))
        && rgba[3].is_finite()
        && (0.0..=1.0).contains(&rgba[3])
}

#[cfg(test)]
mod color_sample_tests {
    use super::plausible_raw_converted_sample;

    #[test]
    fn finite_ycbcr_overshoot_is_not_a_fatal_conversion_error() {
        assert!(plausible_raw_converted_sample([
            -0.016645491,
            0.8023502,
            0.9991765,
            1.0,
        ]));
        assert!(plausible_raw_converted_sample([1.01, 0.0, 0.5, 1.0]));
    }

    #[test]
    fn nonfinite_and_implausible_samples_are_rejected() {
        assert!(!plausible_raw_converted_sample([f32::NAN, 0.5, 0.5, 1.0,]));
        assert!(!plausible_raw_converted_sample([5.0, 0.5, 0.5, 1.0]));
        assert!(!plausible_raw_converted_sample([0.5, 0.5, 0.5, -0.1]));
    }

    #[test]
    fn embedded_sample_external_spv_has_valid_spirv_header() {
        let bytes = include_bytes!("../shaders/sample_external.comp.spv");
        assert!(bytes.len() >= 20 && bytes.len().is_multiple_of(4));
        let magic = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        assert_eq!(
            magic, 0x0723_0203,
            "sample_external.comp.spv magic mismatch"
        );
    }
}
