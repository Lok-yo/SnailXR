//! Explicit pose-dependent stereo calibration scene, isolated from the runtime.
use ash::vk;
use snail_core::Pose;
use std::io::Cursor;
use std::sync::Arc;

use crate::{GpuDevice, GpuError, GpuImage};

#[derive(Clone, Copy, Debug)]
pub struct SceneEye {
    pub pose: Pose,
    /// OpenXR order: left, right, up, down angles in radians.
    pub fov: [f32; 4],
}

fn camera(eyes: [SceneEye; 2], width: u32, height: u32) -> Result<[u8; 112], GpuError> {
    let mut words = [0u32; 28];
    for (eye, source) in eyes.into_iter().enumerate() {
        let q = source.pose.orientation;
        let norm: f32 = q.iter().map(|value| value * value).sum();
        if source
            .pose
            .position
            .iter()
            .chain(q.iter())
            .chain(source.fov.iter())
            .any(|v| !v.is_finite())
            || (norm - 1.0).abs() > 0.01
            || !(source.fov[0] < 0.0
                && source.fov[1] > 0.0
                && source.fov[2] > 0.0
                && source.fov[3] < 0.0)
            || source.fov.iter().any(|v| v.abs() >= 1.55)
        {
            return Err(GpuError::Invalid("invalid stereo scene camera"));
        }
        let base = eye * 12;
        for (i, value) in source.pose.position.into_iter().enumerate() {
            words[base + i] = value.to_bits();
        }
        words[base + 3] = 1f32.to_bits();
        for (i, value) in q.into_iter().enumerate() {
            words[base + 4 + i] = (value / norm.sqrt()).to_bits();
        }
        for (i, value) in source.fov.into_iter().enumerate() {
            words[base + 8 + i] = value.tan().to_bits();
        }
    }
    words[24] = width;
    words[25] = height;
    let mut bytes = [0u8; 112];
    for (word, out) in words
        .into_iter()
        .zip(bytes.as_chunks_mut::<4>().0.iter_mut())
    {
        out.copy_from_slice(&word.to_ne_bytes());
    }
    Ok(bytes)
}

/// One fixed-size storage image/pipeline/command/fence, reused serially. This
/// renders in the controlled application, never inside a runtime XR callback.
pub struct CalibrationScene {
    gpu: GpuDevice,
    source: Arc<GpuImage>,
    view: vk::ImageView,
    descriptor_layout: vk::DescriptorSetLayout,
    descriptor_pool: vk::DescriptorPool,
    descriptor_set: vk::DescriptorSet,
    pipeline_layout: vk::PipelineLayout,
    pipeline: vk::Pipeline,
    pool: vk::CommandPool,
    command: vk::CommandBuffer,
    fence: vk::Fence,
    initialized: bool,
}

impl CalibrationScene {
    pub fn new(gpu: &GpuDevice, width: u32, height: u32) -> Result<Self, GpuError> {
        // SAFETY: live physical device and selected queue family on this context.
        let families = unsafe {
            gpu.0
                .instance
                .get_physical_device_queue_family_properties(gpu.0.physical)
        };
        if !families
            .get(gpu.0.queue_family as usize)
            .is_some_and(|v| v.queue_flags.contains(vk::QueueFlags::COMPUTE))
        {
            return Err(GpuError::Invalid(
                "calibration scene requires a compute-capable graphics queue",
            ));
        }
        // SAFETY: query performs no allocation or queue work.
        let properties = unsafe {
            gpu.0
                .instance
                .get_physical_device_format_properties(gpu.0.physical, vk::Format::R8G8B8A8_UNORM)
        };
        if !properties
            .optimal_tiling_features
            .contains(vk::FormatFeatureFlags::STORAGE_IMAGE)
        {
            return Err(GpuError::Invalid("RGBA8 storage image not supported"));
        }
        let source = gpu.create_rgba_image_usage(width, height, 2, vk::ImageUsageFlags::STORAGE)?;
        let mut scene = Self {
            gpu: gpu.clone(),
            source,
            view: vk::ImageView::null(),
            descriptor_layout: vk::DescriptorSetLayout::null(),
            descriptor_pool: vk::DescriptorPool::null(),
            descriptor_set: vk::DescriptorSet::null(),
            pipeline_layout: vk::PipelineLayout::null(),
            pipeline: vk::Pipeline::null(),
            pool: vk::CommandPool::null(),
            command: vk::CommandBuffer::null(),
            fence: vk::Fence::null(),
            initialized: false,
        };
        let device = &scene.gpu.0.device;
        // SAFETY: all descriptions refer to owned live objects; scene's Drop
        // cleans partially initialized handles on each failed construction step.
        unsafe {
            scene.view = device.create_image_view(
                &vk::ImageViewCreateInfo::default()
                    .image(scene.source.image)
                    .view_type(vk::ImageViewType::TYPE_2D_ARRAY)
                    .format(vk::Format::R8G8B8A8_UNORM)
                    .subresource_range(range()),
                None,
            )?;
            let bindings = [vk::DescriptorSetLayoutBinding::default()
                .binding(0)
                .descriptor_type(vk::DescriptorType::STORAGE_IMAGE)
                .descriptor_count(1)
                .stage_flags(vk::ShaderStageFlags::COMPUTE)];
            scene.descriptor_layout = device.create_descriptor_set_layout(
                &vk::DescriptorSetLayoutCreateInfo::default().bindings(&bindings),
                None,
            )?;
            let sizes = [vk::DescriptorPoolSize {
                ty: vk::DescriptorType::STORAGE_IMAGE,
                descriptor_count: 1,
            }];
            scene.descriptor_pool = device.create_descriptor_pool(
                &vk::DescriptorPoolCreateInfo::default()
                    .max_sets(1)
                    .pool_sizes(&sizes),
                None,
            )?;
            let layouts = [scene.descriptor_layout];
            scene.descriptor_set = device.allocate_descriptor_sets(
                &vk::DescriptorSetAllocateInfo::default()
                    .descriptor_pool(scene.descriptor_pool)
                    .set_layouts(&layouts),
            )?[0];
            let image = [vk::DescriptorImageInfo::default()
                .image_view(scene.view)
                .image_layout(vk::ImageLayout::GENERAL)];
            device.update_descriptor_sets(
                &[vk::WriteDescriptorSet::default()
                    .dst_set(scene.descriptor_set)
                    .dst_binding(0)
                    .descriptor_type(vk::DescriptorType::STORAGE_IMAGE)
                    .image_info(&image)],
                &[],
            );
            let push = [vk::PushConstantRange::default()
                .stage_flags(vk::ShaderStageFlags::COMPUTE)
                .size(112)];
            scene.pipeline_layout = device.create_pipeline_layout(
                &vk::PipelineLayoutCreateInfo::default()
                    .set_layouts(&layouts)
                    .push_constant_ranges(&push),
                None,
            )?;
            let code = ash::util::read_spv(&mut Cursor::new(include_bytes!(
                "../assets/calibration_scene.spv"
            )))
            .map_err(|_| GpuError::Invalid("embedded calibration SPIR-V"))?;
            let shader = device
                .create_shader_module(&vk::ShaderModuleCreateInfo::default().code(&code), None)?;
            let result = device.create_compute_pipelines(
                vk::PipelineCache::null(),
                &[vk::ComputePipelineCreateInfo::default()
                    .layout(scene.pipeline_layout)
                    .stage(
                        vk::PipelineShaderStageCreateInfo::default()
                            .stage(vk::ShaderStageFlags::COMPUTE)
                            .module(shader)
                            .name(c"main"),
                    )],
                None,
            );
            device.destroy_shader_module(shader, None);
            match result {
                Ok(pipelines) => scene.pipeline = pipelines[0],
                Err((partial, error)) => {
                    for pipeline in partial {
                        device.destroy_pipeline(pipeline, None);
                    }
                    return Err(error.into());
                }
            }
            scene.pool = device.create_command_pool(
                &vk::CommandPoolCreateInfo::default()
                    .queue_family_index(gpu.0.queue_family)
                    .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER),
                None,
            )?;
            scene.command = device.allocate_command_buffers(
                &vk::CommandBufferAllocateInfo::default()
                    .command_pool(scene.pool)
                    .level(vk::CommandBufferLevel::PRIMARY)
                    .command_buffer_count(1),
            )?[0];
            scene.fence = device.create_fence(&vk::FenceCreateInfo::default(), None)?;
        }
        Ok(scene)
    }

    /// # Safety
    /// Destination is an acquired/waited, live RGBA8 two-layer image on this
    /// device, at this scene's extent, with TRANSFER_DST usage and current layout
    /// COLOR_ATTACHMENT_OPTIMAL. The caller serializes app/provider queue work
    /// and retains the lease until completion. Never pass a released image.
    pub unsafe fn render(
        &mut self,
        destination: vk::Image,
        eyes: [SceneEye; 2],
    ) -> Result<(), GpuError> {
        if destination == vk::Image::null() {
            return Err(GpuError::Invalid("null scene destination"));
        }
        let bytes = camera(eyes, self.source.width, self.source.height)?;
        let _guard = self
            .gpu
            .0
            .queue_lock
            .lock()
            .map_err(|_| GpuError::Invalid("scene queue lock poisoned"))?;
        let device = &self.gpu.0.device;
        // SAFETY: caller owns destination lease. Our previous render completed
        // its fence, so the fixed command/fence/storage image may be reused.
        unsafe {
            device.reset_fences(&[self.fence])?;
            device.reset_command_buffer(self.command, vk::CommandBufferResetFlags::empty())?;
            device.begin_command_buffer(
                self.command,
                &vk::CommandBufferBeginInfo::default()
                    .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
            )?;
            if !self.initialized {
                barrier(
                    device,
                    self.command,
                    self.source.image,
                    vk::ImageLayout::UNDEFINED,
                    vk::ImageLayout::GENERAL,
                    vk::PipelineStageFlags::TOP_OF_PIPE,
                    vk::PipelineStageFlags::COMPUTE_SHADER,
                    vk::AccessFlags::empty(),
                    vk::AccessFlags::SHADER_WRITE,
                );
            }
            device.cmd_bind_pipeline(self.command, vk::PipelineBindPoint::COMPUTE, self.pipeline);
            device.cmd_bind_descriptor_sets(
                self.command,
                vk::PipelineBindPoint::COMPUTE,
                self.pipeline_layout,
                0,
                &[self.descriptor_set],
                &[],
            );
            device.cmd_push_constants(
                self.command,
                self.pipeline_layout,
                vk::ShaderStageFlags::COMPUTE,
                0,
                &bytes,
            );
            device.cmd_dispatch(
                self.command,
                self.source.width.div_ceil(8),
                self.source.height.div_ceil(8),
                2,
            );
            barrier(
                device,
                self.command,
                self.source.image,
                vk::ImageLayout::GENERAL,
                vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                vk::PipelineStageFlags::COMPUTE_SHADER,
                vk::PipelineStageFlags::TRANSFER,
                vk::AccessFlags::SHADER_WRITE,
                vk::AccessFlags::TRANSFER_READ,
            );
            barrier(
                device,
                self.command,
                destination,
                vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL,
                vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT,
                vk::PipelineStageFlags::TRANSFER,
                vk::AccessFlags::COLOR_ATTACHMENT_WRITE,
                vk::AccessFlags::TRANSFER_WRITE,
            );
            let layers = vk::ImageSubresourceLayers::default()
                .aspect_mask(vk::ImageAspectFlags::COLOR)
                .layer_count(2);
            device.cmd_copy_image(
                self.command,
                self.source.image,
                vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                destination,
                vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                &[vk::ImageCopy::default()
                    .src_subresource(layers)
                    .dst_subresource(layers)
                    .extent(vk::Extent3D {
                        width: self.source.width,
                        height: self.source.height,
                        depth: 1,
                    })],
            );
            barrier(
                device,
                self.command,
                destination,
                vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL,
                vk::PipelineStageFlags::TRANSFER,
                vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT,
                vk::AccessFlags::TRANSFER_WRITE,
                vk::AccessFlags::COLOR_ATTACHMENT_READ | vk::AccessFlags::COLOR_ATTACHMENT_WRITE,
            );
            barrier(
                device,
                self.command,
                self.source.image,
                vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                vk::ImageLayout::GENERAL,
                vk::PipelineStageFlags::TRANSFER,
                vk::PipelineStageFlags::COMPUTE_SHADER,
                vk::AccessFlags::TRANSFER_READ,
                vk::AccessFlags::SHADER_WRITE,
            );
            device.end_command_buffer(self.command)?;
            device.queue_submit(
                self.gpu.0.queue,
                &[vk::SubmitInfo::default().command_buffers(&[self.command])],
                self.fence,
            )?;
            if let Err(error) = device.wait_for_fences(&[self.fence], true, 5_000_000_000) {
                // Lifecycle error cleanup; a hung native driver remains an
                // explicitly unqualified risk, not a bounded-latency promise.
                let _ = device.device_wait_idle();
                return Err(error.into());
            }
        }
        self.initialized = true;
        Ok(())
    }
}

fn range() -> vk::ImageSubresourceRange {
    vk::ImageSubresourceRange::default()
        .aspect_mask(vk::ImageAspectFlags::COLOR)
        .level_count(1)
        .layer_count(2)
}

#[allow(clippy::too_many_arguments)]
unsafe fn barrier(
    device: &ash::Device,
    command: vk::CommandBuffer,
    image: vk::Image,
    old: vk::ImageLayout,
    new: vk::ImageLayout,
    source_stage: vk::PipelineStageFlags,
    target_stage: vk::PipelineStageFlags,
    source_access: vk::AccessFlags,
    target_access: vk::AccessFlags,
) {
    // SAFETY: caller records into its own command, with live same-queue images,
    // and supplies layouts/access masks describing the immediately adjacent work.
    unsafe {
        device.cmd_pipeline_barrier(
            command,
            source_stage,
            target_stage,
            vk::DependencyFlags::empty(),
            &[],
            &[],
            &[vk::ImageMemoryBarrier::default()
                .image(image)
                .subresource_range(range())
                .old_layout(old)
                .new_layout(new)
                .src_access_mask(source_access)
                .dst_access_mask(target_access)
                .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)],
        );
    }
}

impl Drop for CalibrationScene {
    fn drop(&mut self) {
        // SAFETY: render always completed or quiesced its own submitted work.
        // Construction errors have never submitted these resources.
        unsafe {
            let device = &self.gpu.0.device;
            device.destroy_fence(self.fence, None);
            device.destroy_command_pool(self.pool, None);
            device.destroy_pipeline(self.pipeline, None);
            device.destroy_pipeline_layout(self.pipeline_layout, None);
            device.destroy_descriptor_pool(self.descriptor_pool, None);
            device.destroy_descriptor_set_layout(self.descriptor_layout, None);
            device.destroy_image_view(self.view, None);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn camera_layout_has_independent_eyes_and_rejects_bad_projection() {
        let mut eyes = [SceneEye {
            pose: Pose::IDENTITY,
            fov: [-0.7, 0.7, 0.7, -0.7],
        }; 2];
        eyes[0].pose.position[0] = -0.032;
        eyes[1].pose.position[0] = 0.032;
        let bytes = camera(eyes, 320, 360).unwrap();
        assert_eq!(f32::from_ne_bytes(bytes[..4].try_into().unwrap()), -0.032);
        assert_eq!(f32::from_ne_bytes(bytes[48..52].try_into().unwrap()), 0.032);
        assert_eq!(u32::from_ne_bytes(bytes[96..100].try_into().unwrap()), 320);
        eyes[1].pose.orientation = [0.0; 4];
        assert!(camera(eyes, 320, 360).is_err());
        eyes[1].pose = Pose::IDENTITY;
        eyes[0].fov[1] = 1.6;
        assert!(camera(eyes, 320, 360).is_err());
    }
}
