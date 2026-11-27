//! Swapchain of the desktop screen (UX-11).
//!
//! A desktop frame is decoded and converted like an immersive one, then
//! copied once into this swapchain, sized like the stream. The compositor
//! shows it on a cylinder (or quad) layer and reprojects it with the head,
//! so a still desktop costs no copies at all: only new frames are copied.
//!
//! The copy reads a live decoded frame without waiting. Its revision stays
//! "in flight" until the copy's fence signals, and the frame loop keeps that
//! revision out of the recycler like the projection renderer's revisions.

use ash::vk::{self, Handle};
use openxr as xr;

use super::{BootstrapError, DecodedFrame, VulkanContext};

struct Target {
    swapchain: xr::Swapchain<xr::Vulkan>,
    images: Vec<vk::Image>,
    extent: vk::Extent2D,
}

/// Owner of the desktop swapchain and of the copy into it.
pub(super) struct DesktopLayer {
    device: ash::Device,
    queue: vk::Queue,
    command_pool: vk::CommandPool,
    command: vk::CommandBuffer,
    fence: vk::Fence,
    format: vk::Format,
    filter: vk::Filter,
    target: Option<Target>,
    /// Decoded revision the last copy read; 0 once its fence signalled.
    in_flight: u64,
    /// Decoded revision the swapchain shows (0 = nothing yet).
    shown: u64,
    pub(super) copies: u64,
    pub(super) swapchains_created: u64,
}

impl DesktopLayer {
    pub(super) fn create(
        vulkan: &VulkanContext,
        format: vk::Format,
        filter: vk::Filter,
    ) -> Result<Self, BootstrapError> {
        let device = vulkan.device().clone();
        // SAFETY: created on `device`, destroyed by Drop after the fence.
        unsafe {
            let command_pool = device
                .create_command_pool(
                    &vk::CommandPoolCreateInfo::default()
                        .queue_family_index(vulkan.queue_family_index)
                        .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER),
                    None,
                )
                .map_err(|error| BootstrapError::new("create desktop command pool", error))?;
            let command = match device.allocate_command_buffers(
                &vk::CommandBufferAllocateInfo::default()
                    .command_pool(command_pool)
                    .command_buffer_count(1),
            ) {
                Ok(commands) => commands[0],
                Err(error) => {
                    device.destroy_command_pool(command_pool, None);
                    return Err(BootstrapError::new(
                        "allocate desktop command buffer",
                        error,
                    ));
                }
            };
            let fence = match device.create_fence(
                &vk::FenceCreateInfo::default().flags(vk::FenceCreateFlags::SIGNALED),
                None,
            ) {
                Ok(fence) => fence,
                Err(error) => {
                    device.destroy_command_pool(command_pool, None);
                    return Err(BootstrapError::new("create desktop fence", error));
                }
            };
            Ok(Self {
                device,
                queue: vulkan.queue,
                command_pool,
                command,
                fence,
                format,
                filter,
                target: None,
                in_flight: 0,
                shown: 0,
                copies: 0,
                swapchains_created: 0,
            })
        }
    }

    /// Decoded revision a submitted copy may still read (0 = none).
    pub(super) fn in_flight_revision(&mut self) -> Result<u64, BootstrapError> {
        if self.in_flight != 0 {
            // SAFETY: the fence belongs to this device.
            let done = unsafe { self.device.get_fence_status(self.fence) }
                .map_err(|error| BootstrapError::new("poll desktop copy fence", error))?;
            if done {
                self.in_flight = 0;
            }
        }
        Ok(self.in_flight)
    }

    /// The swapchain and its size, once a frame was copied into it.
    pub(super) fn ready(&self) -> Option<(&xr::Swapchain<xr::Vulkan>, vk::Extent2D)> {
        self.target
            .as_ref()
            .filter(|_| self.shown != 0)
            .map(|target| (&target.swapchain, target.extent))
    }

    /// Copies `frame` (decoded revision `revision`) unless it is already
    /// shown or the previous copy still runs (then it is retried next frame).
    pub(super) fn present(
        &mut self,
        session: &xr::Session<xr::Vulkan>,
        frame: DecodedFrame,
        revision: u64,
    ) -> Result<(), BootstrapError> {
        if revision == self.shown || self.in_flight_revision()? != 0 {
            return Ok(());
        }
        if self
            .target
            .as_ref()
            .is_none_or(|target| target.extent != frame.extent)
        {
            // A new desktop size (rare). No copy reads the old swapchain
            // (fence signalled above) and xrDestroySwapchain lets the runtime
            // finish showing it; the layer reappears once this copy lands.
            self.shown = 0;
            self.target = None;
            let swapchain = session
                .create_swapchain(&xr::SwapchainCreateInfo {
                    create_flags: xr::SwapchainCreateFlags::EMPTY,
                    usage_flags: xr::SwapchainUsageFlags::TRANSFER_DST
                        | xr::SwapchainUsageFlags::SAMPLED
                        | xr::SwapchainUsageFlags::COLOR_ATTACHMENT,
                    format: self.format.as_raw() as u32,
                    sample_count: 1,
                    width: frame.extent.width,
                    height: frame.extent.height,
                    face_count: 1,
                    array_size: 1,
                    mip_count: 1,
                })
                .map_err(|error| BootstrapError::new("create desktop swapchain", error))?;
            let images = swapchain
                .enumerate_images()
                .map_err(|error| BootstrapError::new("enumerate desktop swapchain", error))?
                .into_iter()
                .map(vk::Image::from_raw)
                .collect();
            self.target = Some(Target {
                swapchain,
                images,
                extent: frame.extent,
            });
            self.swapchains_created = self.swapchains_created.saturating_add(1);
            log::info!(
                "UX-11 desktop swapchain {}x{} ready",
                frame.extent.width,
                frame.extent.height
            );
        }
        let target = self.target.as_mut().expect("created above");
        let index = target
            .swapchain
            .acquire_image()
            .map_err(|error| BootstrapError::new("acquire desktop swapchain image", error))?;
        target
            .swapchain
            .wait_image(xr::Duration::INFINITE)
            .map_err(|error| BootstrapError::new("wait desktop swapchain image", error))?;
        let destination = *target.images.get(index as usize).ok_or_else(|| {
            BootstrapError::new("copy desktop frame", "swapchain index is out of bounds")
        })?;
        let range = vk::ImageSubresourceRange {
            aspect_mask: vk::ImageAspectFlags::COLOR,
            base_mip_level: 0,
            level_count: 1,
            base_array_layer: 0,
            layer_count: 1,
        };
        let layers = vk::ImageSubresourceLayers {
            aspect_mask: vk::ImageAspectFlags::COLOR,
            mip_level: 0,
            base_array_layer: 0,
            layer_count: 1,
        };
        let corner = vk::Offset3D {
            x: frame.extent.width as i32,
            y: frame.extent.height as i32,
            z: 1,
        };
        let (command, fence) = (self.command, self.fence);
        // SAFETY: OpenXR completed wait_image for `destination`; the command
        // buffer is idle (fence signalled); the decoded image stays alive
        // while `in_flight` names its revision; it is an `R16G16B16A16_SFLOAT`
        // image (linear light when `destination` is sRGB) in TRANSFER_SRC_OPTIMAL
        // so `cmd_blit_image` applies the hardware OETF exactly once without
        // double-gamma washout. The swapchain image is returned in
        // COLOR_ATTACHMENT_OPTIMAL as XR_KHR_vulkan_enable2 requires.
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
                    self.device.cmd_blit_image(
                        command,
                        frame.image,
                        vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                        destination,
                        vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                        &[vk::ImageBlit {
                            src_subresource: layers,
                            src_offsets: [vk::Offset3D::default(), corner],
                            dst_subresource: layers,
                            dst_offsets: [vk::Offset3D::default(), corner],
                        }],
                        self.filter,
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
        let released = target.swapchain.release_image();
        recorded.map_err(|error| BootstrapError::new("submit desktop copy", error))?;
        released.map_err(|error| BootstrapError::new("release desktop swapchain image", error))?;
        self.in_flight = revision;
        self.shown = revision;
        self.copies = self.copies.saturating_add(1);
        Ok(())
    }
}

impl Drop for DesktopLayer {
    fn drop(&mut self) {
        // SAFETY: every handle was created on `self.device`, which outlives
        // this owner; waiting for the fence ends the last copy.
        unsafe {
            let _ = self
                .device
                .wait_for_fences(&[self.fence], true, 1_000_000_000);
            self.target = None;
            self.device.destroy_fence(self.fence, None);
            self.device.destroy_command_pool(self.command_pool, None);
        }
    }
}
