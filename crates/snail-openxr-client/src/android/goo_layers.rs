//! Swapchains of the «Gota» layers (plan `BUBBLE_MENU_ROCIO_PLAN.md`, BUB-5).
//!
//! One swapchain per [`GooLayerSpec`], created before the frame loop, drawn by
//! the compute pipeline of [`crate::goo_pipeline`]. A layer is redrawn only
//! when its uniforms or its atlas changed, and never waits on the GPU: while
//! the previous render runs, the compositor keeps showing the last image.
//!
//! If the pipeline or a layer cannot be created, the layers are reported as
//! unavailable ([`crate::OverlayFrameInput::goo_available`]) and the client
//! falls back to plain image quads (plan B). The frame loop never fails
//! because of them, except for OpenXR swapchain errors.

use std::sync::Arc;
use std::time::{Duration, Instant};

use ash::vk::{self, Handle};
use openxr as xr;

use super::{xr_pose, BootstrapError, VulkanContext};
use crate::goo_pipeline::{AtlasStage, GooCanvas, GooError, GooProgram, TargetUse};
use crate::{GooLayerSpec, GooQuad, OverlayClient, OverlayImage, MAX_GOO_LAYERS};

/// How often the GPU time of the layers is logged.
const SUMMARY_INTERVAL: Duration = Duration::from_secs(10);

struct GooLayer {
    // Declared before `swapchain`: `GooCanvas::drop` waits on in-flight fences
    // before `xrDestroySwapchain` destroys the target swapchain images.
    canvas: GooCanvas,
    swapchain: xr::Swapchain<xr::Vulkan>,
    images: Vec<vk::Image>,
    /// An image was released at least once: the layer can be composed.
    rendered: bool,
}

/// Owner of every «Gota» swapchain and of the compute pipeline.
pub(super) struct GooLayers {
    // Declared before `program`: canvases go first on drop.
    layers: Vec<GooLayer>,
    program: Option<GooProgram>,
    queue: vk::Queue,
    bgra: bool,
    available: bool,
    last_summary: Instant,
}

impl GooLayers {
    /// Never fails: problems are logged and leave the layers unavailable.
    pub(super) fn create(
        session: &xr::Session<xr::Vulkan>,
        vulkan: &VulkanContext,
        format: vk::Format,
        specs: &[GooLayerSpec],
    ) -> Self {
        let mut owner = Self {
            layers: Vec::new(),
            program: None,
            queue: vulkan.queue,
            bgra: matches!(
                format,
                vk::Format::B8G8R8A8_SRGB | vk::Format::B8G8R8A8_UNORM
            ),
            available: false,
            last_summary: Instant::now(),
        };
        if specs.is_empty() {
            return owner;
        }
        match owner.build(session, vulkan, format, specs) {
            Ok(()) => {
                owner.available = true;
                log::info!(
                    "BUB-5 goo layers ready: count={} sizes={:?} format={} bgra={}",
                    owner.layers.len(),
                    specs
                        .iter()
                        .map(|spec| (spec.width, spec.height, spec.atlas_width, spec.atlas_height))
                        .collect::<Vec<_>>(),
                    format.as_raw(),
                    owner.bgra
                );
            }
            Err(error) => {
                owner.layers.clear();
                owner.program = None;
                log::warn!("BUB-5 goo layers unavailable, falling back to image quads: {error}");
            }
        }
        owner
    }

    fn build(
        &mut self,
        session: &xr::Session<xr::Vulkan>,
        vulkan: &VulkanContext,
        format: vk::Format,
        specs: &[GooLayerSpec],
    ) -> Result<(), GooError> {
        if specs.len() > MAX_GOO_LAYERS {
            return Err(GooError {
                stage: "validate goo layers",
                detail: format!("{} layers requested; at most {MAX_GOO_LAYERS}", specs.len()),
            });
        }
        // SAFETY: the instance and physical device belong to `vulkan`.
        let (memory, period, family) = unsafe {
            let instance = &vulkan.instance;
            let properties = instance.get_physical_device_properties(vulkan.physical_device);
            let families =
                instance.get_physical_device_queue_family_properties(vulkan.physical_device);
            let family_props = families.get(vulkan.queue_family_index as usize);
            let supports_compute = family_props
                .is_some_and(|family| family.queue_flags.contains(vk::QueueFlags::COMPUTE));
            if !supports_compute {
                return Err(GooError {
                    stage: "validate goo queue",
                    detail: format!(
                        "queue family {} lacks VK_QUEUE_COMPUTE_BIT",
                        vulkan.queue_family_index
                    ),
                });
            }
            let valid_bits = family_props.map_or(0, |family| family.timestamp_valid_bits);
            (
                instance.get_physical_device_memory_properties(vulkan.physical_device),
                (valid_bits > 0).then_some(properties.limits.timestamp_period),
                vulkan.queue_family_index,
            )
        };
        // Store `program` before creating canvases so any partial build error
        // drops `self.layers` before `self.program` (matching the struct drop order).
        self.program = Some(GooProgram::create(vulkan.device())?);
        let program = self.program.as_ref().expect("program stored above");
        for spec in specs {
            let canvas =
                GooCanvas::create(vulkan.device(), &memory, family, program, *spec, period)?;
            let swapchain = session
                .create_swapchain(&xr::SwapchainCreateInfo {
                    create_flags: xr::SwapchainCreateFlags::EMPTY,
                    usage_flags: xr::SwapchainUsageFlags::TRANSFER_DST
                        | xr::SwapchainUsageFlags::SAMPLED
                        | xr::SwapchainUsageFlags::COLOR_ATTACHMENT,
                    format: format.as_raw() as u32,
                    sample_count: 1,
                    width: spec.width,
                    height: spec.height,
                    face_count: 1,
                    array_size: 1,
                    mip_count: 1,
                })
                .map_err(|error| GooError {
                    stage: "create goo swapchain",
                    detail: error.to_string(),
                })?;
            let images = swapchain
                .enumerate_images()
                .map_err(|error| GooError {
                    stage: "enumerate goo swapchain images",
                    detail: error.to_string(),
                })?
                .into_iter()
                .map(vk::Image::from_raw)
                .collect();
            self.layers.push(GooLayer {
                canvas,
                swapchain,
                images,
                rendered: false,
            });
        }
        Ok(())
    }

    /// The layers can be drawn (none failed).
    pub(super) fn available(&self) -> bool {
        self.available
    }

    /// Draws the layers of `goo` whose uniforms or atlas changed.
    pub(super) fn draw<O: OverlayClient>(
        &mut self,
        overlay: &mut O,
        goo: &[GooQuad],
    ) -> Result<(), BootstrapError> {
        if !self.available {
            return Ok(());
        }
        let mut seen = [false; MAX_GOO_LAYERS];
        for quad in goo {
            if !crate::goo_quad_is_submittable(quad, self.layers.len()) {
                continue;
            }
            if seen[quad.layer] {
                continue;
            }
            seen[quad.layer] = true;
            let uploaded = self.layers[quad.layer].canvas.atlas_revision();
            let atlas = overlay.latest_goo_atlas(quad.layer, uploaded);
            if let Err(error) = self.draw_one(quad, atlas) {
                match error {
                    DrawError::OpenXr(error) => return Err(error),
                    DrawError::Vulkan(error) => {
                        log::warn!(
                            "BUB-5 goo layer {} failed, falling back to image quads: {error}",
                            quad.layer
                        );
                        self.available = false;
                        return Ok(());
                    }
                }
            }
        }
        if self.last_summary.elapsed() >= SUMMARY_INTERVAL {
            self.log_summary();
        }
        Ok(())
    }

    fn draw_one(
        &mut self,
        quad: &GooQuad,
        atlas: Option<Arc<OverlayImage>>,
    ) -> Result<(), DrawError> {
        let bgra = self.bgra;
        let queue = self.queue;
        let layer = &mut self.layers[quad.layer];
        if let Some(image) = atlas {
            let staged = layer
                .canvas
                .stage_atlas(&image)
                .map_err(DrawError::Vulkan)?;
            match staged {
                AtlasStage::Rejected => {
                    log::warn!(
                        "BUB-5 goo layer {} rejected atlas {}x{} ({} bytes)",
                        quad.layer,
                        image.width,
                        image.height,
                        image.rgba.len()
                    );
                }
                AtlasStage::Busy => {
                    layer.canvas.note_deferred();
                    return Ok(());
                }
                AtlasStage::Staged | AtlasStage::Unchanged => {}
            }
        }
        if !layer.canvas.needs_render(&quad.uniforms, bgra) {
            layer.canvas.note_unchanged();
            return Ok(());
        }
        if !layer.canvas.is_idle().map_err(DrawError::Vulkan)? {
            layer.canvas.note_deferred();
            return Ok(());
        }
        let index = layer
            .swapchain
            .acquire_image()
            .map_err(|error| DrawError::OpenXr(BootstrapError::new("acquire goo image", error)))?;
        layer
            .swapchain
            .wait_image(xr::Duration::INFINITE)
            .map_err(|error| DrawError::OpenXr(BootstrapError::new("wait goo image", error)))?;
        let rendered = match layer.images.get(index as usize) {
            Some(&image) => {
                layer
                    .canvas
                    .render(queue, &quad.uniforms, image, TargetUse::SWAPCHAIN, bgra)
            }
            None => Err(GooError {
                stage: "render goo layer",
                detail: "swapchain index is out of bounds".into(),
            }),
        };
        // Release even after a failed render so the swapchain stays usable.
        layer
            .swapchain
            .release_image()
            .map_err(|error| DrawError::OpenXr(BootstrapError::new("release goo image", error)))?;
        rendered.map_err(DrawError::Vulkan)?;
        layer.rendered = true;
        Ok(())
    }

    /// Quad layers for the drawn «Gota» layers of `goo`, in order.
    pub(super) fn quads<'a>(
        &'a self,
        space: &'a xr::Space,
        goo: &[GooQuad],
    ) -> Vec<xr::CompositionLayerQuad<'a, xr::Vulkan>> {
        if !self.available {
            return Vec::new();
        }
        goo.iter()
            .filter(|quad| {
                crate::goo_quad_is_submittable(quad, self.layers.len())
                    && self.layers[quad.layer].rendered
            })
            .map(|quad| {
                let layer = &self.layers[quad.layer];
                let spec = layer.canvas.spec();
                xr::CompositionLayerQuad::new()
                    .layer_flags(xr::CompositionLayerFlags::BLEND_TEXTURE_SOURCE_ALPHA)
                    .space(space)
                    .eye_visibility(xr::EyeVisibility::BOTH)
                    .sub_image(
                        xr::SwapchainSubImage::new()
                            .swapchain(&layer.swapchain)
                            .image_array_index(0)
                            .image_rect(xr::Rect2Di {
                                offset: xr::Offset2Di { x: 0, y: 0 },
                                extent: xr::Extent2Di {
                                    width: spec.width as i32,
                                    height: spec.height as i32,
                                },
                            }),
                    )
                    .pose(xr_pose(quad.pose))
                    .size(xr::Extent2Df {
                        width: quad.size[0],
                        height: quad.size[1],
                    })
            })
            .collect()
    }

    /// Logs the counters and GPU time of every layer.
    pub(super) fn log_summary(&mut self) {
        self.last_summary = Instant::now();
        for (index, layer) in self.layers.iter_mut().enumerate() {
            layer.canvas.harvest_timing_if_idle();
            let stats = layer.canvas.stats;
            if stats.renders == 0 && stats.unchanged == 0 {
                continue;
            }
            let spec = layer.canvas.spec();
            log::info!(
                "BUB-5 goo layer {index} {}x{}: renders={} unchanged={} deferred={} atlas_uploads={} gpu_ms_mean={} gpu_ms_max={:.3}",
                spec.width,
                spec.height,
                stats.renders,
                stats.unchanged,
                stats.deferred,
                stats.atlas_uploads,
                stats
                    .gpu_ms_mean()
                    .map_or_else(|| "n/a".to_string(), |ms| format!("{ms:.3}")),
                stats.gpu_ns_max / 1e6
            );
        }
    }
}

enum DrawError {
    /// The OpenXR swapchain failed: fatal like every other layer.
    OpenXr(BootstrapError),
    /// The Vulkan side failed: the layers become unavailable (plan B).
    Vulkan(GooError),
}
