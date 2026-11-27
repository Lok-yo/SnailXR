//! Swapchains and uploads of the application quad layers (UX-8).
//!
//! One swapchain per [`OverlayLayerSpec`], created before the frame loop. An
//! upload copies the new pixels into a persistently mapped staging buffer and
//! records one `vkCmdCopyBufferToImage` into the acquired swapchain image. It
//! happens only when the client publishes a newer revision, and never waits:
//! if the previous copy from the same staging buffer is still running, the
//! upload is retried next frame.

use std::sync::Arc;

use ash::vk::{self, Handle};
use openxr as xr;

use super::{BootstrapError, VulkanContext};
use crate::{copy_overlay_pixels, OverlayImage, OverlayLayerSpec, MAX_OVERLAY_LAYERS};

struct OverlayLayer {
    spec: OverlayLayerSpec,
    swapchain: xr::Swapchain<xr::Vulkan>,
    images: Vec<vk::Image>,
    staging: vk::Buffer,
    staging_memory: vk::DeviceMemory,
    staging_bytes: *mut u8,
    staging_len: usize,
    command: vk::CommandBuffer,
    fence: vk::Fence,
    uploaded_revision: u64,
    rejected_revision: u64,
}

/// Owner of every overlay swapchain and its upload resources.
pub(super) struct OverlayLayers {
    device: ash::Device,
    queue: vk::Queue,
    command_pool: vk::CommandPool,
    layers: Vec<OverlayLayer>,
    bgra: bool,
    pub(super) uploads: u64,
    pub(super) upload_bytes: u64,
    pub(super) deferred_uploads: u64,
}

impl OverlayLayers {
    pub(super) fn create(
        session: &xr::Session<xr::Vulkan>,
        vulkan: &VulkanContext,
        format: vk::Format,
        specs: &[OverlayLayerSpec],
    ) -> Result<Self, BootstrapError> {
        if specs.len() > MAX_OVERLAY_LAYERS {
            return Err(BootstrapError::new(
                "validate overlay layers",
                format!(
                    "{} layers requested; at most {MAX_OVERLAY_LAYERS}",
                    specs.len()
                ),
            ));
        }
        if let Some(spec) = specs.iter().find(|spec| !spec.is_valid()) {
            return Err(BootstrapError::new(
                "validate overlay layers",
                format!("invalid layer size {}x{}", spec.width, spec.height),
            ));
        }
        let device = vulkan.device().clone();
        let mut owner = Self {
            device: device.clone(),
            queue: vulkan.queue,
            command_pool: vk::CommandPool::null(),
            layers: Vec::with_capacity(specs.len()),
            bgra: matches!(
                format,
                vk::Format::B8G8R8A8_SRGB | vk::Format::B8G8R8A8_UNORM
            ),
            uploads: 0,
            upload_bytes: 0,
            deferred_uploads: 0,
        };
        if specs.is_empty() {
            return Ok(owner);
        }
        // SAFETY: the instance and physical device belong to `vulkan`.
        let memory_properties = unsafe {
            vulkan
                .instance
                .get_physical_device_memory_properties(vulkan.physical_device)
        };
        // SAFETY: every handle below is created on `device` and owned by
        // `owner`, whose Drop destroys whatever was created if a later step fails.
        unsafe {
            owner.command_pool = device
                .create_command_pool(
                    &vk::CommandPoolCreateInfo::default()
                        .queue_family_index(vulkan.queue_family_index)
                        .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER),
                    None,
                )
                .map_err(|error| BootstrapError::new("create overlay command pool", error))?;
            let commands = device
                .allocate_command_buffers(
                    &vk::CommandBufferAllocateInfo::default()
                        .command_pool(owner.command_pool)
                        .command_buffer_count(specs.len() as u32),
                )
                .map_err(|error| BootstrapError::new("allocate overlay command buffers", error))?;
            for (spec, command) in specs.iter().zip(commands) {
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
                    .map_err(|error| BootstrapError::new("create overlay swapchain", error))?;
                let images = swapchain
                    .enumerate_images()
                    .map_err(|error| {
                        BootstrapError::new("enumerate overlay swapchain images", error)
                    })?
                    .into_iter()
                    .map(vk::Image::from_raw)
                    .collect::<Vec<_>>();
                let staging_len = spec.width as usize * spec.height as usize * 4;
                let staging = device
                    .create_buffer(
                        &vk::BufferCreateInfo::default()
                            .size(staging_len as u64)
                            .usage(vk::BufferUsageFlags::TRANSFER_SRC)
                            .sharing_mode(vk::SharingMode::EXCLUSIVE),
                        None,
                    )
                    .map_err(|error| BootstrapError::new("create overlay staging buffer", error))?;
                let requirements = device.get_buffer_memory_requirements(staging);
                let wanted =
                    vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT;
                let Some(memory_type_index) = memory_properties.memory_types
                    [..memory_properties.memory_type_count as usize]
                    .iter()
                    .enumerate()
                    .find(|(index, memory_type)| {
                        requirements.memory_type_bits & (1_u32 << index) != 0
                            && memory_type.property_flags.contains(wanted)
                    })
                    .map(|(index, _)| index as u32)
                else {
                    device.destroy_buffer(staging, None);
                    return Err(BootstrapError::new(
                        "allocate overlay staging memory",
                        "no host-visible coherent memory type",
                    ));
                };
                let staging_memory = match device.allocate_memory(
                    &vk::MemoryAllocateInfo::default()
                        .allocation_size(requirements.size)
                        .memory_type_index(memory_type_index),
                    None,
                ) {
                    Ok(memory) => memory,
                    Err(error) => {
                        device.destroy_buffer(staging, None);
                        return Err(BootstrapError::new(
                            "allocate overlay staging memory",
                            error,
                        ));
                    }
                };
                let mapped = device
                    .bind_buffer_memory(staging, staging_memory, 0)
                    .and_then(|()| {
                        device.map_memory(
                            staging_memory,
                            0,
                            vk::WHOLE_SIZE,
                            vk::MemoryMapFlags::empty(),
                        )
                    });
                let staging_bytes = match mapped {
                    Ok(pointer) => pointer.cast::<u8>(),
                    Err(error) => {
                        device.destroy_buffer(staging, None);
                        device.free_memory(staging_memory, None);
                        return Err(BootstrapError::new("map overlay staging memory", error));
                    }
                };
                let fence = match device.create_fence(
                    &vk::FenceCreateInfo::default().flags(vk::FenceCreateFlags::SIGNALED),
                    None,
                ) {
                    Ok(fence) => fence,
                    Err(error) => {
                        device.destroy_buffer(staging, None);
                        device.free_memory(staging_memory, None);
                        return Err(BootstrapError::new("create overlay fence", error));
                    }
                };
                owner.layers.push(OverlayLayer {
                    spec: *spec,
                    swapchain,
                    images,
                    staging,
                    staging_memory,
                    staging_bytes,
                    staging_len,
                    command,
                    fence,
                    uploaded_revision: 0,
                    rejected_revision: 0,
                });
            }
        }
        log::info!(
            "UX-8 overlay layers ready: count={} sizes={:?} format={}",
            owner.layers.len(),
            owner
                .layers
                .iter()
                .map(|layer| (layer.spec.width, layer.spec.height))
                .collect::<Vec<_>>(),
            format.as_raw()
        );
        Ok(owner)
    }

    pub(super) fn len(&self) -> usize {
        self.layers.len()
    }

    pub(super) fn is_empty(&self) -> bool {
        self.layers.is_empty()
    }

    /// Revision currently shown by `layer` (0 = never uploaded).
    pub(super) fn uploaded_revision(&self, layer: usize) -> u64 {
        self.layers
            .get(layer)
            .map_or(u64::MAX, |layer| layer.uploaded_revision)
    }

    /// True once `layer` has released an image the compositor can show.
    pub(super) fn is_ready(&self, layer: usize) -> bool {
        self.uploaded_revision(layer) != 0 && layer < self.layers.len()
    }

    pub(super) fn swapchain(&self, layer: usize) -> &xr::Swapchain<xr::Vulkan> {
        &self.layers[layer].swapchain
    }

    /// Uploads `image` into `layer` unless the staging buffer is still in use.
    pub(super) fn upload(
        &mut self,
        layer_index: usize,
        image: &Arc<OverlayImage>,
    ) -> Result<(), BootstrapError> {
        let bgra = self.bgra;
        let Some(layer) = self.layers.get_mut(layer_index) else {
            return Ok(());
        };
        if image.revision <= layer.uploaded_revision || image.revision == layer.rejected_revision {
            return Ok(());
        }
        if !image.matches(layer.spec) {
            layer.rejected_revision = image.revision;
            log::warn!(
                "UX-8 overlay layer {layer_index} rejected image {}x{} ({} bytes); swapchain is {}x{}",
                image.width,
                image.height,
                image.rgba.len(),
                layer.spec.width,
                layer.spec.height
            );
            return Ok(());
        }
        // SAFETY: the fence belongs to this device. A pending copy still reads
        // the staging buffer, so the upload is deferred instead of waiting.
        let idle = unsafe { self.device.get_fence_status(layer.fence) }
            .map_err(|error| BootstrapError::new("poll overlay upload fence", error))?;
        if !idle {
            self.deferred_uploads = self.deferred_uploads.saturating_add(1);
            return Ok(());
        }
        // SAFETY: the mapping covers `staging_len` bytes, stays mapped for the
        // owner's lifetime and no GPU work reads it (fence signaled above).
        let staging =
            unsafe { std::slice::from_raw_parts_mut(layer.staging_bytes, layer.staging_len) };
        copy_overlay_pixels(&image.rgba, staging, bgra);

        let index = layer
            .swapchain
            .acquire_image()
            .map_err(|error| BootstrapError::new("acquire overlay swapchain image", error))?;
        layer
            .swapchain
            .wait_image(xr::Duration::INFINITE)
            .map_err(|error| BootstrapError::new("wait overlay swapchain image", error))?;
        let destination = *layer.images.get(index as usize).ok_or_else(|| {
            BootstrapError::new("upload overlay image", "swapchain index is out of bounds")
        })?;
        let range = vk::ImageSubresourceRange {
            aspect_mask: vk::ImageAspectFlags::COLOR,
            base_mip_level: 0,
            level_count: 1,
            base_array_layer: 0,
            layer_count: 1,
        };
        let command = layer.command;
        let fence = layer.fence;
        let staging_buffer = layer.staging;
        let extent = vk::Extent3D {
            width: layer.spec.width,
            height: layer.spec.height,
            depth: 1,
        };
        // SAFETY: OpenXR completed wait_image for `destination`; the command
        // buffer and fence are idle (fence signaled); every handle belongs to
        // `self.device`. The image is returned in COLOR_ATTACHMENT_OPTIMAL as
        // XR_KHR_vulkan_enable2 requires, and release follows the submission.
        let recorded = unsafe {
            self.device
                .reset_fences(&[fence])
                .and_then(|()| {
                    self.device
                        .reset_command_buffer(command, vk::CommandBufferResetFlags::empty())
                })
                .and_then(|()| {
                    self.device.begin_command_buffer(
                        command,
                        &vk::CommandBufferBeginInfo::default()
                            .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
                    )
                })
                .and_then(|()| {
                    let to_transfer = vk::ImageMemoryBarrier::default()
                        .src_access_mask(vk::AccessFlags::empty())
                        .dst_access_mask(vk::AccessFlags::TRANSFER_WRITE)
                        .old_layout(vk::ImageLayout::UNDEFINED)
                        .new_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
                        .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                        .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                        .image(destination)
                        .subresource_range(range);
                    self.device.cmd_pipeline_barrier(
                        command,
                        vk::PipelineStageFlags::TOP_OF_PIPE,
                        vk::PipelineStageFlags::TRANSFER,
                        vk::DependencyFlags::empty(),
                        &[],
                        &[],
                        &[to_transfer],
                    );
                    self.device.cmd_copy_buffer_to_image(
                        command,
                        staging_buffer,
                        destination,
                        vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                        &[vk::BufferImageCopy {
                            buffer_offset: 0,
                            buffer_row_length: 0,
                            buffer_image_height: 0,
                            image_subresource: vk::ImageSubresourceLayers {
                                aspect_mask: vk::ImageAspectFlags::COLOR,
                                mip_level: 0,
                                base_array_layer: 0,
                                layer_count: 1,
                            },
                            image_offset: vk::Offset3D::default(),
                            image_extent: extent,
                        }],
                    );
                    let to_attachment = vk::ImageMemoryBarrier::default()
                        .src_access_mask(vk::AccessFlags::TRANSFER_WRITE)
                        .dst_access_mask(vk::AccessFlags::COLOR_ATTACHMENT_READ)
                        .old_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
                        .new_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)
                        .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                        .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                        .image(destination)
                        .subresource_range(range);
                    self.device.cmd_pipeline_barrier(
                        command,
                        vk::PipelineStageFlags::TRANSFER,
                        vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT,
                        vk::DependencyFlags::empty(),
                        &[],
                        &[],
                        &[to_attachment],
                    );
                    self.device.end_command_buffer(command)
                })
                .and_then(|()| {
                    let commands = [command];
                    self.device.queue_submit(
                        self.queue,
                        &[vk::SubmitInfo::default().command_buffers(&commands)],
                        fence,
                    )
                })
        };
        // Release even after a recording failure so the swapchain stays usable.
        let released = layer.swapchain.release_image();
        recorded.map_err(|error| BootstrapError::new("submit overlay upload", error))?;
        released.map_err(|error| BootstrapError::new("release overlay swapchain image", error))?;
        layer.uploaded_revision = image.revision;
        self.uploads = self.uploads.saturating_add(1);
        self.upload_bytes = self.upload_bytes.saturating_add(layer.staging_len as u64);
        Ok(())
    }
}

impl Drop for OverlayLayers {
    fn drop(&mut self) {
        // SAFETY: every listed handle was created on `self.device`, which
        // outlives this owner (declared earlier in the frame loop). Waiting for
        // the fences ends every copy that still reads a staging buffer.
        unsafe {
            for layer in &self.layers {
                let _ = self
                    .device
                    .wait_for_fences(&[layer.fence], true, 1_000_000_000);
            }
            for layer in self.layers.drain(..) {
                self.device.destroy_fence(layer.fence, None);
                self.device.unmap_memory(layer.staging_memory);
                self.device.destroy_buffer(layer.staging, None);
                self.device.free_memory(layer.staging_memory, None);
                drop(layer.swapchain);
            }
            if self.command_pool != vk::CommandPool::null() {
                self.device.destroy_command_pool(self.command_pool, None);
            }
        }
    }
}
