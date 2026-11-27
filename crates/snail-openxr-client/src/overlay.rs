//! Application-drawn quad layers composed over the projection (the in-headset
//! menu, its laser and the hold-B ring).
//!
//! The frame loop owns OpenXR and Vulkan; the application owns the content.
//! Each rendered frame the loop hands an [`OverlayClient`] the located head and
//! aim poses plus the raw controller input, and gets back the quads to compose,
//! the controller input to forward to the PC and local haptic pulses.
//!
//! Layer pixels live in fixed-size swapchains declared once by
//! [`OverlayClient::layer_specs`]. Content is uploaded only when the image
//! revision returned by [`OverlayClient::latest_image`] changes, so an idle
//! menu costs no texture uploads.
//!
//! «Gota» layers (plan `BUBBLE_MENU_ROCIO_PLAN.md`, BUB-5) are drawn by the
//! GPU instead: each frame the client describes the liquid scene as
//! [`GooUniforms`] in a [`GooQuad`], and the loop runs the compute shader of
//! `snail-ui` into the layer's swapchain, only when the uniforms or the atlas
//! ([`OverlayClient::latest_goo_atlas`]) changed. They are composed after the
//! desktop layer and before the image quads, so the laser stays on top.

use std::sync::Arc;

use snail_core::{ControllerInputSnapshot, HapticPulse, ReferenceSpaceGeneration, TimestampNs};
pub use snail_ui::GooUniforms;

/// Most quad layers an application may declare. Quest composes 16 layers per
/// frame including the projection; with the [`MAX_GOO_LAYERS`] and the desktop
/// layer this still keeps a margin.
pub const MAX_OVERLAY_LAYERS: usize = 8;
/// Most «Gota» layers an application may declare: the menu, the watch, the
/// «Streamers» bubble (RFC-0010) and a debug scene. Worst case per frame:
/// projection + 8 quads + 4 «Gota» + desktop layer = 14 of Quest's 16.
pub const MAX_GOO_LAYERS: usize = 4;
/// Largest side of an overlay swapchain in pixels.
pub const MAX_OVERLAY_EXTENT: u32 = 2048;

/// Position (metres) and unit orientation quaternion `[x, y, z, w]` in the
/// application's LOCAL reference space, without velocities.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RigidPose {
    pub position: [f32; 3],
    pub orientation: [f32; 4],
}

impl RigidPose {
    pub const IDENTITY: Self = Self {
        position: [0.0; 3],
        orientation: [0.0, 0.0, 0.0, 1.0],
    };
}

/// Size of one overlay swapchain, fixed for the session.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct OverlayLayerSpec {
    pub width: u32,
    pub height: u32,
}

impl OverlayLayerSpec {
    pub fn is_valid(self) -> bool {
        (1..=MAX_OVERLAY_EXTENT).contains(&self.width)
            && (1..=MAX_OVERLAY_EXTENT).contains(&self.height)
    }
}

/// Size of one «Gota» layer and of its content atlas, fixed for the session.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct GooLayerSpec {
    pub width: u32,
    pub height: u32,
    pub atlas_width: u32,
    pub atlas_height: u32,
}

impl GooLayerSpec {
    pub fn is_valid(self) -> bool {
        self.layer().is_valid() && self.atlas().is_valid()
    }

    /// The layer extent.
    pub fn layer(self) -> OverlayLayerSpec {
        OverlayLayerSpec {
            width: self.width,
            height: self.height,
        }
    }

    /// The atlas extent; [`OverlayClient::latest_goo_atlas`] images must match.
    pub fn atlas(self) -> OverlayLayerSpec {
        OverlayLayerSpec {
            width: self.atlas_width,
            height: self.atlas_height,
        }
    }
}

/// Tightly packed RGBA8 pixels, sRGB-encoded with premultiplied alpha, row 0
/// at the top of the quad.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OverlayImage {
    pub width: u32,
    pub height: u32,
    /// Strictly increasing per layer; the loop uploads only newer revisions.
    pub revision: u64,
    pub rgba: Vec<u8>,
}

impl OverlayImage {
    /// True when the pixel buffer matches the declared extent and `spec`.
    pub fn matches(&self, spec: OverlayLayerSpec) -> bool {
        self.width == spec.width
            && self.height == spec.height
            && self.rgba.len() == spec.width as usize * spec.height as usize * 4
    }
}

/// Minimum opacity required to submit a quad when the runtime does not support
/// `XR_KHR_composition_layer_color_scale_bias` (below this the quad is omitted
/// instead of flashing opaque).
pub const MIN_OPAQUE_FALLBACK_OPACITY: f32 = 0.02;

/// One quad to compose this frame.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct OverlayQuad {
    /// Index into [`OverlayClient::layer_specs`].
    pub layer: usize,
    /// Quad centre and orientation; the quad faces +Z of its pose.
    pub pose: RigidPose,
    /// Width and height in metres.
    pub size: [f32; 2],
    /// Layer opacity in `0.0..=1.0` (`1.0` = opaque). Applied via
    /// `XR_KHR_composition_layer_color_scale_bias` when supported.
    pub opacity: f32,
    /// Linear colour scale in `0.0..=1.0` (`1.0` = unchanged) that darkens
    /// the layer without making it transparent, e.g. the keyboard following
    /// [`OverlayFrameOutput::brightness`]. Ignored without the extension.
    pub brightness: f32,
}

impl OverlayQuad {
    /// Builds an opaque (`opacity = 1.0`) overlay quad.
    pub const fn new(layer: usize, pose: RigidPose, size: [f32; 2]) -> Self {
        Self {
            layer,
            pose,
            size,
            opacity: 1.0,
            brightness: 1.0,
        }
    }

    /// Returns this quad with its layer opacity set to `opacity`.
    pub const fn with_opacity(mut self, opacity: f32) -> Self {
        self.opacity = opacity;
        self
    }

    /// Returns this quad darkened to the linear colour scale `brightness`.
    pub const fn with_brightness(mut self, brightness: f32) -> Self {
        self.brightness = brightness;
        self
    }
}

/// Premultiplied RGBA color scale for `XR_KHR_composition_layer_color_scale_bias`.
///
/// Overlay quads carry premultiplied alpha (`BLEND_TEXTURE_SOURCE_ALPHA`), so
/// all four channels are scaled by `opacity`; `brightness` scales only the
/// colour, so the quad gets darker without getting more transparent.
/// Non-finite values count as `1.0`. Returns `None` when both are `1.0`
/// (`>= 1.0 - 1e-4`), so no extension struct needs to be chained.
pub fn quad_color_scale(opacity: f32, brightness: f32) -> Option<[f32; 4]> {
    let unit = |value: f32| {
        if value.is_finite() {
            value.clamp(0.0, 1.0)
        } else {
            1.0
        }
    };
    let (alpha, brightness) = (unit(opacity), unit(brightness));
    if alpha >= 1.0 - 1e-4 && brightness >= 1.0 - 1e-4 {
        return None;
    }
    let colour = alpha * brightness;
    Some([colour, colour, colour, alpha])
}

/// Linear colour scale of the content (brightness plan): the projection
/// layer, the desktop screen and the native desktop layer. `1.0` by default;
/// overlay quads choose theirs with [`OverlayQuad::brightness`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ContentBrightness {
    scale: f32,
}

impl Default for ContentBrightness {
    fn default() -> Self {
        Self { scale: 1.0 }
    }
}

impl ContentBrightness {
    /// `scale` clamped to `0.0..=1.0`; non-finite values mean `1.0`.
    pub fn new(scale: f32) -> Self {
        let scale = if scale.is_finite() {
            scale.clamp(0.0, 1.0)
        } else {
            1.0
        };
        Self { scale }
    }

    /// The linear colour scale.
    pub fn scale(self) -> f32 {
        self.scale
    }

    /// The colour scale to chain, or `None` when the content is unchanged.
    pub fn dimmed(self) -> Option<f32> {
        (self.scale < 1.0 - 1e-4).then_some(self.scale)
    }
}

/// One «Gota» layer to draw and compose this frame.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GooQuad {
    /// Index into [`OverlayClient::goo_layer_specs`].
    pub layer: usize,
    /// Quad centre and orientation; the quad faces +Z of its pose.
    pub pose: RigidPose,
    /// Width and height in metres.
    pub size: [f32; 2],
    /// The scene in layer pixels (`snail_ui::GooScene::uniforms`). The layer
    /// is redrawn only when these or the atlas change.
    pub uniforms: GooUniforms,
}

/// A video layer whose pixels a platform video decoder writes straight into
/// (`XR_KHR_android_surface_swapchain`), composed as an opaque quad after the
/// projection and before the [`OverlayQuad`]s. Used for the native desktop
/// layer stream.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SurfaceLayerRequest {
    /// Size of the surface buffers in pixels (the decoded video size).
    pub width: u32,
    pub height: u32,
    /// Quad centre and orientation; the quad faces +Z of its pose.
    pub pose: RigidPose,
    /// Width and height in metres.
    pub size: [f32; 2],
    /// Compose the quad this frame (the surface stays alive either way).
    pub visible: bool,
}

/// A reference to an Android `ANativeWindow` that a video decoder renders
/// into. Cloning acquires another reference and dropping releases one, so a
/// decoder may keep using the window after the layer was destroyed (its
/// frames then go nowhere).
pub struct NativeWindow {
    window: *mut std::ffi::c_void,
}

// SAFETY: `ANativeWindow` is reference counted and thread safe.
unsafe impl Send for NativeWindow {}
// SAFETY: as above; no method mutates through a shared reference.
unsafe impl Sync for NativeWindow {}

#[cfg(target_os = "android")]
unsafe extern "C" {
    fn ANativeWindow_acquire(window: *mut std::ffi::c_void);
    fn ANativeWindow_release(window: *mut std::ffi::c_void);
}

impl NativeWindow {
    /// Takes over one reference the caller already holds on `window`.
    ///
    /// # Safety
    ///
    /// `window` must be a valid `ANativeWindow*` whose reference the caller
    /// transfers to the returned value.
    #[cfg(target_os = "android")]
    pub(crate) unsafe fn from_owned(window: *mut std::ffi::c_void) -> Self {
        Self { window }
    }

    /// The `ANativeWindow*`, valid while `self` lives.
    pub fn as_ptr(&self) -> *mut std::ffi::c_void {
        self.window
    }
}

impl Clone for NativeWindow {
    fn clone(&self) -> Self {
        #[cfg(target_os = "android")]
        // SAFETY: `self` holds a reference, so the window is alive.
        unsafe {
            ANativeWindow_acquire(self.window);
        }
        Self {
            window: self.window,
        }
    }
}

impl Drop for NativeWindow {
    fn drop(&mut self) {
        #[cfg(target_os = "android")]
        // SAFETY: releases the reference this value owns.
        unsafe {
            ANativeWindow_release(self.window);
        }
    }
}

impl std::fmt::Debug for NativeWindow {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_tuple("NativeWindow")
            .field(&self.window)
            .finish()
    }
}

/// Most refresh rates reported by `XR_FB_display_refresh_rate`.
pub const MAX_DISPLAY_REFRESH_RATES: usize = 8;

/// Display refresh rates of the headset (`XR_FB_display_refresh_rate`).
/// Empty when the runtime lacks the extension.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct DisplayRefresh {
    /// Current rate in hertz; 0 when unknown.
    pub current_hz: f32,
    supported: [f32; MAX_DISPLAY_REFRESH_RATES],
    count: u8,
}

impl DisplayRefresh {
    /// Keeps the finite positive rates, ascending and without duplicates,
    /// up to [`MAX_DISPLAY_REFRESH_RATES`].
    pub fn new(current_hz: f32, rates: &[f32]) -> Self {
        let mut refresh = Self {
            current_hz: if current_hz.is_finite() && current_hz > 0.0 {
                current_hz
            } else {
                0.0
            },
            ..Self::default()
        };
        let mut sorted: Vec<f32> = rates
            .iter()
            .copied()
            .filter(|rate| rate.is_finite() && *rate > 0.0)
            .collect();
        sorted.sort_by(f32::total_cmp);
        sorted.dedup_by(|a, b| (*a - *b).abs() < 0.01);
        for rate in sorted.into_iter().take(MAX_DISPLAY_REFRESH_RATES) {
            refresh.supported[usize::from(refresh.count)] = rate;
            refresh.count += 1;
        }
        refresh
    }

    /// Supported rates in hertz, ascending.
    pub fn supported(&self) -> &[f32] {
        &self.supported[..usize::from(self.count)]
    }

    /// The supported rate within 0.5 Hz of `hz` (runtimes report 72.0 or
    /// 72.00001 alike).
    pub fn matching(&self, hz: f32) -> Option<f32> {
        self.supported()
            .iter()
            .copied()
            .find(|rate| (rate - hz).abs() < 0.5)
    }
}

/// What the loop knows this frame. Poses are `None` when not located (session
/// not focused, controller asleep, tracking lost).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct OverlayFrameInput {
    /// Headset monotonic time when the frame is predicted to be displayed.
    pub display_time: TimestampNs,
    pub reference_space_generation: ReferenceSpaceGeneration,
    /// The session has input focus (no system UI on top).
    pub focused: bool,
    pub head: Option<RigidPose>,
    /// `[left, right]` aim poses: origin at the controller tip, pointing -Z.
    pub aim: [Option<RigidPose>; 2],
    /// `[left, right]` grip poses (`/input/grip/pose`): origin in the
    /// handle, +Y out of the top face, -Z along the closed fist.
    pub grip: [Option<RigidPose>; 2],
    /// `[left, right]` raw controller input.
    pub inputs: [Option<ControllerInputSnapshot>; 2],
    /// Headset refresh rates; empty without `XR_FB_display_refresh_rate`.
    pub display_refresh: DisplayRefresh,
    /// Active desktop screen geometry when presenting the desktop layer, so
    /// the overlay can cast controller pointers against it (`POINTER_V1`).
    pub desktop_shape: Option<crate::DesktopShape>,
    /// The «Gota» layers of [`OverlayClient::goo_layer_specs`] can be drawn.
    /// `false` when none were declared or the GPU path failed to start: the
    /// client then falls back to plain image quads (plan B).
    pub goo_available: bool,
    /// `XR_KHR_composition_layer_color_scale_bias` is available, so
    /// [`OverlayQuad::opacity`] smoothly fades quad layers.
    pub opacity_available: bool,
}

/// What the client wants this frame. The loop clears it before each call and
/// copies `inputs` into `forwarded_inputs`, so a client that does nothing
/// forwards everything unchanged.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct OverlayFrameOutput {
    /// Composed in order, after the projection layer and [`Self::goo`].
    pub quads: Vec<OverlayQuad>,
    /// «Gota» layers, composed in order before [`Self::quads`] (cleared each
    /// frame). Ignored unless [`OverlayFrameInput::goo_available`].
    pub goo: Vec<GooQuad>,
    /// Closer «Gota» layers (such as the controller watch), composed in order
    /// *after* [`Self::quads`] so the distant menu panel cannot occlude them.
    pub foreground_goo: Vec<GooQuad>,
    /// Image quads (such as the watch laser/cursor) composed in order *after*
    /// [`Self::foreground_goo`].
    pub foreground_quads: Vec<OverlayQuad>,
    /// `[left, right]` input published to the PC instead of the raw input.
    pub forwarded_inputs: [Option<ControllerInputSnapshot>; 2],
    /// Local vibrations (at most a few per frame are applied).
    pub haptics: Vec<HapticPulse>,
    /// Display refresh rate to switch to; ignored unless it is one of
    /// [`DisplayRefresh::supported`] and differs from the current one.
    pub request_refresh_hz: Option<f32>,
    /// Size and shape of the desktop screen (UX-11). Kept between frames.
    pub desktop_layout: crate::DesktopLayout,
    /// Place the desktop screen in front of the head again (cleared each frame).
    pub desktop_recenter: bool,
    /// Brightness of the content the PC sends (projection, desktop screen
    /// and native desktop layer). Kept between frames.
    pub brightness: ContentBrightness,
    /// Native video layer to keep alive and compose (cleared each frame).
    /// The loop creates its surface on the first request, recreates it when
    /// the size changes and destroys it once no request comes.
    pub surface_layer: Option<SurfaceLayerRequest>,
}

/// Application side of the overlay layers. Called on the XR thread: every
/// method must return quickly and never block.
pub trait OverlayClient {
    /// Swapchain sizes, queried once before the frame loop.
    fn layer_specs(&self) -> Vec<OverlayLayerSpec>;

    /// Called once per rendered frame.
    fn frame(&mut self, input: &OverlayFrameInput, output: &mut OverlayFrameOutput);

    /// The newest image of `layer` when its revision is greater than
    /// `uploaded_revision` (0 = nothing uploaded yet), otherwise `None`.
    fn latest_image(&mut self, layer: usize, uploaded_revision: u64) -> Option<Arc<OverlayImage>>;

    /// «Gota» layer sizes, queried once before the frame loop. At most
    /// [`MAX_GOO_LAYERS`].
    fn goo_layer_specs(&self) -> Vec<GooLayerSpec> {
        Vec::new()
    }

    /// The newest content atlas of «Gota» layer `layer`, like
    /// [`Self::latest_image`]. Until one arrives the atlas is transparent.
    fn latest_goo_atlas(
        &mut self,
        layer: usize,
        uploaded_revision: u64,
    ) -> Option<Arc<OverlayImage>> {
        let _ = (layer, uploaded_revision);
        None
    }

    /// The surface of [`OverlayFrameOutput::surface_layer`] exists now:
    /// decoders render into `window` (`width × height` buffers).
    fn surface_layer_created(&mut self, window: NativeWindow, width: u32, height: u32) {
        let _ = (window, width, height);
    }

    /// The surface layer is gone (no more requests, a new size, or the
    /// runtime refused it); frames rendered into the old window are lost.
    fn surface_layer_destroyed(&mut self) {}

    /// Anchor of the desktop screen (UX-11) recentred in front of `head`:
    /// when the desktop first shows and on
    /// [`OverlayFrameOutput::desktop_recenter`]. The screen goes `distance`
    /// metres along the anchor's -Z, facing its +Z. Defaults to
    /// [`crate::desktop_anchor`] (the head's heading on the horizon).
    fn desktop_anchor(&self, head: RigidPose) -> RigidPose {
        crate::desktop_anchor(head)
    }
}

/// Overlay that draws nothing and forwards input unchanged.
#[derive(Clone, Copy, Debug, Default)]
pub struct NoOverlay;

impl OverlayClient for NoOverlay {
    fn layer_specs(&self) -> Vec<OverlayLayerSpec> {
        Vec::new()
    }

    fn frame(&mut self, _input: &OverlayFrameInput, _output: &mut OverlayFrameOutput) {}

    fn latest_image(
        &mut self,
        _layer: usize,
        _uploaded_revision: u64,
    ) -> Option<Arc<OverlayImage>> {
        None
    }
}

/// An optional overlay: `None` behaves like [`NoOverlay`].
impl<T: OverlayClient> OverlayClient for Option<T> {
    fn layer_specs(&self) -> Vec<OverlayLayerSpec> {
        self.as_ref().map(T::layer_specs).unwrap_or_default()
    }

    fn frame(&mut self, input: &OverlayFrameInput, output: &mut OverlayFrameOutput) {
        if let Some(overlay) = self {
            overlay.frame(input, output);
        }
    }

    fn latest_image(&mut self, layer: usize, uploaded_revision: u64) -> Option<Arc<OverlayImage>> {
        self.as_mut()?.latest_image(layer, uploaded_revision)
    }

    fn goo_layer_specs(&self) -> Vec<GooLayerSpec> {
        self.as_ref().map(T::goo_layer_specs).unwrap_or_default()
    }

    fn latest_goo_atlas(
        &mut self,
        layer: usize,
        uploaded_revision: u64,
    ) -> Option<Arc<OverlayImage>> {
        self.as_mut()?.latest_goo_atlas(layer, uploaded_revision)
    }

    fn surface_layer_created(&mut self, window: NativeWindow, width: u32, height: u32) {
        if let Some(overlay) = self {
            overlay.surface_layer_created(window, width, height);
        }
    }

    fn surface_layer_destroyed(&mut self) {
        if let Some(overlay) = self {
            overlay.surface_layer_destroyed();
        }
    }

    fn desktop_anchor(&self, head: RigidPose) -> RigidPose {
        match self {
            Some(overlay) => overlay.desktop_anchor(head),
            None => crate::desktop_anchor(head),
        }
    }
}

/// Copies premultiplied RGBA8 `source` into `destination`, swapping red and
/// blue when the swapchain is BGRA.
pub fn copy_overlay_pixels(source: &[u8], destination: &mut [u8], bgra: bool) {
    let length = source.len().min(destination.len());
    let (source, destination) = (&source[..length], &mut destination[..length]);
    if !bgra {
        destination.copy_from_slice(source);
        return;
    }
    let (source, _) = source.as_chunks::<4>();
    let (destination, _) = destination.as_chunks_mut::<4>();
    for (from, to) in source.iter().zip(destination) {
        *to = [from[2], from[1], from[0], from[3]];
    }
}

/// True when `quad` can be submitted: known layer, finite pose with a unit
/// quaternion, positive finite size, and finite positive opacity in `0.0..=1.0`.
pub fn quad_is_submittable(quad: &OverlayQuad, layer_count: usize) -> bool {
    let finite = |values: &[f32]| values.iter().all(|value| value.is_finite());
    let [x, y, z, w] = quad.pose.orientation;
    let norm = x * x + y * y + z * z + w * w;
    quad.layer < layer_count
        && finite(&quad.pose.position)
        && finite(&quad.pose.orientation)
        && (norm - 1.0).abs() < 1e-3
        && quad.size.iter().all(|side| side.is_finite() && *side > 0.0)
        && quad.opacity.is_finite()
        && quad.opacity > 0.0
        && quad.opacity <= 1.0
}

/// True when `quad` should be submitted given runtime opacity support.
///
/// Without `XR_KHR_composition_layer_color_scale_bias`, quads below
/// [`MIN_OPAQUE_FALLBACK_OPACITY`] are skipped instead of rendering opaque.
pub fn quad_should_submit(quad: &OverlayQuad, layer_count: usize, opacity_supported: bool) -> bool {
    quad_is_submittable(quad, layer_count)
        && (opacity_supported || quad.opacity >= MIN_OPAQUE_FALLBACK_OPACITY)
}

/// True when `quad` can be submitted: known layer, finite pose with a unit
/// quaternion and a positive finite size.
pub fn goo_quad_is_submittable(quad: &GooQuad, layer_count: usize) -> bool {
    quad_is_submittable(
        &OverlayQuad::new(quad.layer, quad.pose, quad.size),
        layer_count,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn quad(layer: usize) -> OverlayQuad {
        OverlayQuad::new(layer, RigidPose::IDENTITY, [1.0, 0.5])
    }

    #[test]
    fn bgra_copy_swaps_red_and_blue_only() {
        let source = [1, 2, 3, 4, 5, 6, 7, 8];
        let mut rgba = [0; 8];
        copy_overlay_pixels(&source, &mut rgba, false);
        assert_eq!(rgba, source);
        let mut bgra = [0; 8];
        copy_overlay_pixels(&source, &mut bgra, true);
        assert_eq!(bgra, [3, 2, 1, 4, 7, 6, 5, 8]);
    }

    #[test]
    fn invalid_quads_are_not_submitted() {
        assert!(quad_is_submittable(&quad(0), 1));
        assert!(!quad_is_submittable(&quad(1), 1));
        let mut bad = quad(0);
        bad.pose.orientation = [0.0, 0.0, 0.0, 2.0];
        assert!(!quad_is_submittable(&bad, 1));
        bad = quad(0);
        bad.pose.position[1] = f32::NAN;
        assert!(!quad_is_submittable(&bad, 1));
        bad = quad(0);
        bad.size = [0.0, 1.0];
        assert!(!quad_is_submittable(&bad, 1));
        assert!(!quad_is_submittable(&quad(0).with_opacity(0.0), 1));
        assert!(!quad_is_submittable(&quad(0).with_opacity(-0.1), 1));
        assert!(!quad_is_submittable(&quad(0).with_opacity(1.1), 1));
        assert!(!quad_is_submittable(&quad(0).with_opacity(f32::NAN), 1));
        assert!(quad_is_submittable(&quad(0).with_opacity(0.5), 1));
    }

    #[test]
    fn quad_opacity_builds_premultiplied_scale_and_fallback_cutoff() {
        assert_eq!(quad_color_scale(1.0, 1.0), None);
        assert_eq!(quad_color_scale(0.99995, 1.0), None);
        assert_eq!(quad_color_scale(0.5, 1.0), Some([0.5, 0.5, 0.5, 0.5]));
        assert_eq!(quad_color_scale(0.0, 1.0), Some([0.0, 0.0, 0.0, 0.0]));
        assert_eq!(quad_color_scale(f32::NAN, 1.0), None);

        let faint = quad(0).with_opacity(0.01);
        assert!(quad_should_submit(&quad(0).with_brightness(0.03), 1, false));
        assert!(quad_should_submit(&faint, 1, true));
        assert!(!quad_should_submit(&faint, 1, false));
        let visible = quad(0).with_opacity(0.05);
        assert!(quad_should_submit(&visible, 1, true));
        assert!(quad_should_submit(&visible, 1, false));
    }

    #[test]
    fn brightness_darkens_colour_but_keeps_alpha() {
        assert_eq!(quad_color_scale(1.0, 0.25), Some([0.25, 0.25, 0.25, 1.0]));
        assert_eq!(quad_color_scale(0.5, 0.5), Some([0.25, 0.25, 0.25, 0.5]));
        assert_eq!(quad_color_scale(1.0, f32::INFINITY), None);
        assert_eq!(quad_color_scale(1.0, 2.0), None);
        assert_eq!(quad_color_scale(1.0, -1.0), Some([0.0, 0.0, 0.0, 1.0]));

        assert_eq!(OverlayFrameOutput::default().brightness.scale(), 1.0);
        assert_eq!(ContentBrightness::default().dimmed(), None);
        assert_eq!(ContentBrightness::new(0.4).dimmed(), Some(0.4));
        assert_eq!(ContentBrightness::new(f32::NAN).dimmed(), None);
        assert_eq!(ContentBrightness::new(3.0).scale(), 1.0);
        assert_eq!(ContentBrightness::new(-3.0).scale(), 0.0);
    }

    #[test]
    fn image_and_spec_validation() {
        let spec = OverlayLayerSpec {
            width: 2,
            height: 3,
        };
        assert!(spec.is_valid());
        assert!(!OverlayLayerSpec {
            width: 0,
            height: 3
        }
        .is_valid());
        let image = OverlayImage {
            width: 2,
            height: 3,
            revision: 1,
            rgba: vec![0; 24],
        };
        assert!(image.matches(spec));
        assert!(!OverlayImage {
            rgba: vec![0; 20],
            ..image
        }
        .matches(spec));
    }

    #[test]
    fn refresh_rates_are_sorted_and_matched_loosely() {
        let refresh = DisplayRefresh::new(72.0, &[90.0, 72.0, f32::NAN, 120.0, 72.00001, -1.0]);
        assert_eq!(refresh.supported(), [72.0, 90.0, 120.0]);
        assert_eq!(refresh.matching(90.2), Some(90.0));
        assert_eq!(refresh.matching(80.0), None);
        assert_eq!(DisplayRefresh::new(f32::INFINITY, &[]).current_hz, 0.0);
        let many: Vec<f32> = (1..=20).map(|hz| hz as f32 * 10.0).collect();
        assert_eq!(
            DisplayRefresh::new(0.0, &many).supported().len(),
            MAX_DISPLAY_REFRESH_RATES
        );
    }

    #[test]
    fn no_overlay_is_inert() {
        let mut overlay = NoOverlay;
        assert!(overlay.layer_specs().is_empty());
        assert!(overlay.latest_image(0, 0).is_none());
        assert!(overlay.goo_layer_specs().is_empty());
        assert!(overlay.latest_goo_atlas(0, 0).is_none());
        let mut none: Option<NoOverlay> = None;
        assert!(none.goo_layer_specs().is_empty());
        assert!(none.latest_goo_atlas(0, 0).is_none());
    }

    #[test]
    fn goo_specs_and_quads_are_validated() {
        let spec = GooLayerSpec {
            width: 1024,
            height: 640,
            atlas_width: 1024,
            atlas_height: 1024,
        };
        assert!(spec.is_valid());
        assert_eq!(spec.atlas().width, 1024);
        assert!(!GooLayerSpec {
            atlas_height: MAX_OVERLAY_EXTENT + 1,
            ..spec
        }
        .is_valid());
        let scene = snail_ui::GooScene::new(
            snail_ui::GooField::new(10.0),
            snail_ui::Appearance::Nacar.liquid(),
        );
        let quad = GooQuad {
            layer: 0,
            pose: RigidPose::IDENTITY,
            size: [0.8, 0.5],
            uniforms: scene.uniforms(),
        };
        assert!(goo_quad_is_submittable(&quad, 1));
        assert!(!goo_quad_is_submittable(&quad, 0));
        assert!(!goo_quad_is_submittable(
            &GooQuad {
                size: [f32::NAN, 0.5],
                ..quad
            },
            1
        ));
    }
}
