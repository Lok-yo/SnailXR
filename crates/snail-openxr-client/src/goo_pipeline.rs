//! Vulkan side of the «Gota» layers (plan `BUBBLE_MENU_ROCIO_PLAN.md`, BUB-5).
//!
//! [`GooProgram`] is the compute pipeline of `snail_ui::GOO_SHADER_SPV`.
//! [`GooCanvas`] holds what one layer needs: its uniform buffer, its content
//! atlas and an `R8G8B8A8_UNORM` storage image the shader writes. A render
//! records, in one command buffer: the atlas upload when there is a new one,
//! the dispatch between two timestamps, and a copy of the storage image into
//! the target image (a swapchain image on the headset, a readback image in the
//! PC test). The copy is raw bytes, which is exactly what the image layers
//! upload too: premultiplied sRGB-encoded bytes, so an `_SRGB` swapchain
//! shows them like the CPU canvas. BGRA swapchains get swizzled bytes.
//!
//! Nothing here waits on the GPU: a render or an atlas upload while the
//! previous submission still runs is deferred to the next frame. The code has
//! no OpenXR and no logging, so the same pipeline runs in the PC test.

use std::fmt;
use std::io::Cursor;

use ash::vk;
use snail_ui::{GooUniforms, GOO_SHADER_SPV, GOO_UNIFORM_WORDS, GOO_WORKGROUP};

use crate::{GooLayerSpec, OverlayImage};

const UNIFORM_BYTES: u64 = (GOO_UNIFORM_WORDS * 4) as u64;
const STORAGE_FORMAT: vk::Format = vk::Format::R8G8B8A8_UNORM;
const COLOR_RANGE: vk::ImageSubresourceRange = vk::ImageSubresourceRange {
    aspect_mask: vk::ImageAspectFlags::COLOR,
    base_mip_level: 0,
    level_count: 1,
    base_array_layer: 0,
    layer_count: 1,
};
const COLOR_LAYERS: vk::ImageSubresourceLayers = vk::ImageSubresourceLayers {
    aspect_mask: vk::ImageAspectFlags::COLOR,
    mip_level: 0,
    base_array_layer: 0,
    layer_count: 1,
};

/// A failed Vulkan step.
#[derive(Debug)]
pub(crate) struct GooError {
    pub(crate) stage: &'static str,
    pub(crate) detail: String,
}

impl GooError {
    fn new(stage: &'static str, detail: impl fmt::Display) -> Self {
        Self {
            stage,
            detail: detail.to_string(),
        }
    }
}

impl fmt::Display for GooError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}: {}", self.stage, self.detail)
    }
}

/// The compute pipeline, shared by every «Gota» layer.
pub(crate) struct GooProgram {
    device: ash::Device,
    shader: vk::ShaderModule,
    sampler: vk::Sampler,
    set_layout: vk::DescriptorSetLayout,
    pipeline_layout: vk::PipelineLayout,
    pipeline: vk::Pipeline,
    /// The same shader with the appearance wave compiled in (BUB-8).
    wave_pipeline: vk::Pipeline,
}

impl GooProgram {
    pub(crate) fn create(device: &ash::Device) -> Result<Self, GooError> {
        let mut program = Self {
            device: device.clone(),
            shader: vk::ShaderModule::null(),
            sampler: vk::Sampler::null(),
            set_layout: vk::DescriptorSetLayout::null(),
            pipeline_layout: vk::PipelineLayout::null(),
            pipeline: vk::Pipeline::null(),
            wave_pipeline: vk::Pipeline::null(),
        };
        let words = ash::util::read_spv(&mut Cursor::new(GOO_SHADER_SPV))
            .map_err(|error| GooError::new("read goo shader", error))?;
        let bindings = [
            vk::DescriptorSetLayoutBinding::default()
                .binding(0)
                .descriptor_type(vk::DescriptorType::UNIFORM_BUFFER)
                .descriptor_count(1)
                .stage_flags(vk::ShaderStageFlags::COMPUTE),
            vk::DescriptorSetLayoutBinding::default()
                .binding(1)
                .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                .descriptor_count(1)
                .stage_flags(vk::ShaderStageFlags::COMPUTE),
            vk::DescriptorSetLayoutBinding::default()
                .binding(2)
                .descriptor_type(vk::DescriptorType::STORAGE_IMAGE)
                .descriptor_count(1)
                .stage_flags(vk::ShaderStageFlags::COMPUTE),
        ];
        let push_constants = [vk::PushConstantRange::default()
            .stage_flags(vk::ShaderStageFlags::COMPUTE)
            .offset(0)
            .size(16)];
        // SAFETY: every handle is created on `device` and stored in `program`
        // as soon as it exists, so its Drop destroys it if a later step fails.
        unsafe {
            program.shader = device
                .create_shader_module(&vk::ShaderModuleCreateInfo::default().code(&words), None)
                .map_err(|error| GooError::new("create goo shader", error))?;
            program.sampler = device
                .create_sampler(
                    &vk::SamplerCreateInfo::default()
                        .mag_filter(vk::Filter::NEAREST)
                        .min_filter(vk::Filter::NEAREST)
                        .mipmap_mode(vk::SamplerMipmapMode::NEAREST)
                        .address_mode_u(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                        .address_mode_v(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                        .address_mode_w(vk::SamplerAddressMode::CLAMP_TO_EDGE),
                    None,
                )
                .map_err(|error| GooError::new("create goo sampler", error))?;
            program.set_layout = device
                .create_descriptor_set_layout(
                    &vk::DescriptorSetLayoutCreateInfo::default().bindings(&bindings),
                    None,
                )
                .map_err(|error| GooError::new("create goo descriptor layout", error))?;
            let set_layouts = [program.set_layout];
            program.pipeline_layout = device
                .create_pipeline_layout(
                    &vk::PipelineLayoutCreateInfo::default()
                        .set_layouts(&set_layouts)
                        .push_constant_ranges(&push_constants),
                    None,
                )
                .map_err(|error| GooError::new("create goo pipeline layout", error))?;
            // Specialization constant 0 (`WAVE`, a 32-bit bool): off for the
            // usual pipeline, on for the one drawing appearance waves.
            let entries = [vk::SpecializationMapEntry::default()
                .constant_id(0)
                .offset(0)
                .size(4)];
            for (wave, label) in [
                (false, "create goo pipeline"),
                (true, "create goo wave pipeline"),
            ] {
                let data = u32::from(wave).to_le_bytes();
                let specialization = vk::SpecializationInfo::default()
                    .map_entries(&entries)
                    .data(&data);
                let stage = vk::PipelineShaderStageCreateInfo::default()
                    .stage(vk::ShaderStageFlags::COMPUTE)
                    .module(program.shader)
                    .name(c"main")
                    .specialization_info(&specialization);
                let pipeline = device
                    .create_compute_pipelines(
                        vk::PipelineCache::null(),
                        &[vk::ComputePipelineCreateInfo::default()
                            .stage(stage)
                            .layout(program.pipeline_layout)],
                        None,
                    )
                    .map_err(|(_, error)| GooError::new(label, error))?[0];
                if wave {
                    program.wave_pipeline = pipeline;
                } else {
                    program.pipeline = pipeline;
                }
            }
        }
        Ok(program)
    }
}

impl Drop for GooProgram {
    fn drop(&mut self) {
        // SAFETY: the handles were created on `self.device` (null ones are
        // ignored by Vulkan); every GooCanvas using them is dropped first.
        unsafe {
            self.device.destroy_pipeline(self.pipeline, None);
            self.device.destroy_pipeline(self.wave_pipeline, None);
            self.device
                .destroy_pipeline_layout(self.pipeline_layout, None);
            self.device
                .destroy_descriptor_set_layout(self.set_layout, None);
            self.device.destroy_sampler(self.sampler, None);
            self.device.destroy_shader_module(self.shader, None);
        }
    }
}

/// Counters of one layer, for the logs.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct GooStats {
    /// Shader runs.
    pub(crate) renders: u64,
    /// Frames whose uniforms and atlas were unchanged: no GPU work.
    pub(crate) unchanged: u64,
    /// Frames skipped because the previous render was still running.
    pub(crate) deferred: u64,
    pub(crate) atlas_uploads: u64,
    /// GPU time of the dispatches measured so far.
    pub(crate) gpu_samples: u64,
    pub(crate) gpu_ns_total: f64,
    pub(crate) gpu_ns_max: f64,
}

impl GooStats {
    /// Mean GPU time of a dispatch in milliseconds.
    pub(crate) fn gpu_ms_mean(&self) -> Option<f64> {
        (self.gpu_samples > 0).then(|| self.gpu_ns_total / self.gpu_samples as f64 / 1e6)
    }
}

/// What [`GooCanvas::stage_atlas`] did with an image.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum AtlasStage {
    /// Copied; the next render uploads it.
    Staged,
    /// Not newer than the staged or rejected one.
    Unchanged,
    /// Wrong size; reported once per revision, then ignored.
    Rejected,
    /// The previous render still reads the staging buffer: retry next frame.
    Busy,
}

/// Where the target image goes after the copy, and who reads it next.
#[derive(Clone, Copy)]
pub(crate) struct TargetUse {
    pub(crate) layout: vk::ImageLayout,
    pub(crate) access: vk::AccessFlags,
    pub(crate) stage: vk::PipelineStageFlags,
}

impl TargetUse {
    /// An OpenXR swapchain image handed back to the compositor
    /// (`XR_KHR_vulkan_enable2` expects COLOR_ATTACHMENT_OPTIMAL).
    #[cfg_attr(not(target_os = "android"), allow(dead_code))] // Used by the frame loop.
    pub(crate) const SWAPCHAIN: Self = Self {
        layout: vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL,
        access: vk::AccessFlags::COLOR_ATTACHMENT_READ,
        stage: vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT,
    };
}

/// Double-buffered per-frame submission slots so OpenXR pipelining (CPU
/// recording frame N+1 while frame N is still on the GPU) does not halve
/// animation refresh rate.
const FRAME_SLOTS: usize = 2;

struct FrameSlot {
    output: vk::Image,
    output_view: vk::ImageView,
    uniform_buffer: vk::Buffer,
    uniform_bytes: *mut u8,
    descriptor_set: vk::DescriptorSet,
    command: vk::CommandBuffer,
    fence: vk::Fence,
    timestamps: Option<vk::QueryPool>,
    /// True only while a submission is in flight on `fence`.
    submitted: bool,
    /// A submission whose timestamps were not read yet.
    timing_pending: bool,
}

impl FrameSlot {
    fn empty() -> Self {
        Self {
            output: vk::Image::null(),
            output_view: vk::ImageView::null(),
            uniform_buffer: vk::Buffer::null(),
            uniform_bytes: std::ptr::null_mut(),
            descriptor_set: vk::DescriptorSet::null(),
            command: vk::CommandBuffer::null(),
            fence: vk::Fence::null(),
            timestamps: None,
            submitted: false,
            timing_pending: false,
        }
    }
}

/// Resources of one «Gota» layer.
pub(crate) struct GooCanvas {
    device: ash::Device,
    spec: GooLayerSpec,
    pipeline: vk::Pipeline,
    wave_pipeline: vk::Pipeline,
    pipeline_layout: vk::PipelineLayout,
    memories: Vec<vk::DeviceMemory>,
    atlas: vk::Image,
    atlas_view: vk::ImageView,
    atlas_staging: vk::Buffer,
    atlas_staging_bytes: *mut u8,
    descriptor_pool: vk::DescriptorPool,
    command_pool: vk::CommandPool,
    slots: [FrameSlot; FRAME_SLOTS],
    next_slot: usize,
    /// Nanoseconds per timestamp tick, when the queue has timestamps.
    timestamp_period_ns: Option<f64>,
    atlas_initialized: bool,
    atlas_pending: bool,
    atlas_revision: u64,
    atlas_rejected: u64,
    last_uniforms: Option<GooUniforms>,
    last_bgra: bool,
    pub(crate) stats: GooStats,
}

impl GooCanvas {
    /// `timestamp_period_ns` is `VkPhysicalDeviceLimits::timestampPeriod`
    /// when the queue family has valid timestamp bits, `None` otherwise.
    pub(crate) fn create(
        device: &ash::Device,
        memory: &vk::PhysicalDeviceMemoryProperties,
        queue_family_index: u32,
        program: &GooProgram,
        spec: GooLayerSpec,
        timestamp_period_ns: Option<f32>,
    ) -> Result<Self, GooError> {
        if !spec.is_valid() {
            return Err(GooError::new(
                "validate goo layer",
                format!(
                    "invalid sizes {}x{} atlas {}x{}",
                    spec.width, spec.height, spec.atlas_width, spec.atlas_height
                ),
            ));
        }
        let period = timestamp_period_ns
            .filter(|period| *period > 0.0)
            .map(f64::from);
        let mut canvas = Self {
            device: device.clone(),
            spec,
            pipeline: program.pipeline,
            wave_pipeline: program.wave_pipeline,
            pipeline_layout: program.pipeline_layout,
            memories: Vec::new(),
            atlas: vk::Image::null(),
            atlas_view: vk::ImageView::null(),
            atlas_staging: vk::Buffer::null(),
            atlas_staging_bytes: std::ptr::null_mut(),
            descriptor_pool: vk::DescriptorPool::null(),
            command_pool: vk::CommandPool::null(),
            slots: [FrameSlot::empty(), FrameSlot::empty()],
            next_slot: 0,
            timestamp_period_ns: period,
            atlas_initialized: false,
            atlas_pending: false,
            atlas_revision: 0,
            atlas_rejected: 0,
            last_uniforms: None,
            last_bgra: false,
            stats: GooStats::default(),
        };
        // SAFETY: every handle is created on `device` and stored in `canvas`
        // right away, so its Drop releases it if a later step fails.
        unsafe {
            let (atlas, view) = canvas.create_image(
                memory,
                spec.atlas_width,
                spec.atlas_height,
                vk::ImageUsageFlags::SAMPLED | vk::ImageUsageFlags::TRANSFER_DST,
            )?;
            (canvas.atlas, canvas.atlas_view) = (atlas, view);
            let atlas_bytes = u64::from(spec.atlas_width) * u64::from(spec.atlas_height) * 4;
            (canvas.atlas_staging, canvas.atlas_staging_bytes) = canvas.create_mapped_buffer(
                memory,
                atlas_bytes,
                vk::BufferUsageFlags::TRANSFER_SRC,
            )?;

            let slot_count = FRAME_SLOTS as u32;
            let pool_sizes = [
                vk::DescriptorPoolSize::default()
                    .ty(vk::DescriptorType::UNIFORM_BUFFER)
                    .descriptor_count(slot_count),
                vk::DescriptorPoolSize::default()
                    .ty(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                    .descriptor_count(slot_count),
                vk::DescriptorPoolSize::default()
                    .ty(vk::DescriptorType::STORAGE_IMAGE)
                    .descriptor_count(slot_count),
            ];
            canvas.descriptor_pool = device
                .create_descriptor_pool(
                    &vk::DescriptorPoolCreateInfo::default()
                        .max_sets(slot_count)
                        .pool_sizes(&pool_sizes),
                    None,
                )
                .map_err(|error| GooError::new("create goo descriptor pool", error))?;
            let set_layouts = [program.set_layout; FRAME_SLOTS];
            let descriptor_sets = device
                .allocate_descriptor_sets(
                    &vk::DescriptorSetAllocateInfo::default()
                        .descriptor_pool(canvas.descriptor_pool)
                        .set_layouts(&set_layouts),
                )
                .map_err(|error| GooError::new("allocate goo descriptor set", error))?;

            canvas.command_pool = device
                .create_command_pool(
                    &vk::CommandPoolCreateInfo::default()
                        .queue_family_index(queue_family_index)
                        .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER),
                    None,
                )
                .map_err(|error| GooError::new("create goo command pool", error))?;
            let commands = device
                .allocate_command_buffers(
                    &vk::CommandBufferAllocateInfo::default()
                        .command_pool(canvas.command_pool)
                        .command_buffer_count(slot_count),
                )
                .map_err(|error| GooError::new("allocate goo command buffer", error))?;

            for index in 0..FRAME_SLOTS {
                let (output, output_view) = canvas.create_image(
                    memory,
                    spec.width,
                    spec.height,
                    vk::ImageUsageFlags::STORAGE | vk::ImageUsageFlags::TRANSFER_SRC,
                )?;
                let (uniform_buffer, uniform_bytes) = canvas.create_mapped_buffer(
                    memory,
                    UNIFORM_BYTES,
                    vk::BufferUsageFlags::UNIFORM_BUFFER,
                )?;
                let fence = device
                    .create_fence(
                        &vk::FenceCreateInfo::default().flags(vk::FenceCreateFlags::SIGNALED),
                        None,
                    )
                    .map_err(|error| GooError::new("create goo fence", error))?;
                let timestamps = period.and_then(|_| {
                    device
                        .create_query_pool(
                            &vk::QueryPoolCreateInfo::default()
                                .query_type(vk::QueryType::TIMESTAMP)
                                .query_count(2),
                            None,
                        )
                        .ok()
                });
                let descriptor_set = descriptor_sets[index];
                let slot = &mut canvas.slots[index];
                slot.output = output;
                slot.output_view = output_view;
                slot.uniform_buffer = uniform_buffer;
                slot.uniform_bytes = uniform_bytes;
                slot.descriptor_set = descriptor_set;
                slot.command = commands[index];
                slot.fence = fence;
                slot.timestamps = timestamps;

                let buffer_info = [vk::DescriptorBufferInfo::default()
                    .buffer(uniform_buffer)
                    .offset(0)
                    .range(UNIFORM_BYTES)];
                let atlas_info = [vk::DescriptorImageInfo::default()
                    .sampler(program.sampler)
                    .image_view(canvas.atlas_view)
                    .image_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)];
                let output_info = [vk::DescriptorImageInfo::default()
                    .image_view(output_view)
                    .image_layout(vk::ImageLayout::GENERAL)];
                device.update_descriptor_sets(
                    &[
                        vk::WriteDescriptorSet::default()
                            .dst_set(descriptor_set)
                            .dst_binding(0)
                            .descriptor_type(vk::DescriptorType::UNIFORM_BUFFER)
                            .buffer_info(&buffer_info),
                        vk::WriteDescriptorSet::default()
                            .dst_set(descriptor_set)
                            .dst_binding(1)
                            .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                            .image_info(&atlas_info),
                        vk::WriteDescriptorSet::default()
                            .dst_set(descriptor_set)
                            .dst_binding(2)
                            .descriptor_type(vk::DescriptorType::STORAGE_IMAGE)
                            .image_info(&output_info),
                    ],
                    &[],
                );
            }
        }
        Ok(canvas)
    }

    /// # Safety
    /// Called during creation; the returned handles belong to `self.device`.
    unsafe fn create_image(
        &mut self,
        memory: &vk::PhysicalDeviceMemoryProperties,
        width: u32,
        height: u32,
        usage: vk::ImageUsageFlags,
    ) -> Result<(vk::Image, vk::ImageView), GooError> {
        let device = &self.device;
        // SAFETY: plain object creation on a live device; the caller stores
        // the handles (memory goes to `self.memories`).
        unsafe {
            let image = device
                .create_image(
                    &vk::ImageCreateInfo::default()
                        .image_type(vk::ImageType::TYPE_2D)
                        .format(STORAGE_FORMAT)
                        .extent(vk::Extent3D {
                            width,
                            height,
                            depth: 1,
                        })
                        .mip_levels(1)
                        .array_layers(1)
                        .samples(vk::SampleCountFlags::TYPE_1)
                        .tiling(vk::ImageTiling::OPTIMAL)
                        .usage(usage)
                        .sharing_mode(vk::SharingMode::EXCLUSIVE)
                        .initial_layout(vk::ImageLayout::UNDEFINED),
                    None,
                )
                .map_err(|error| GooError::new("create goo image", error))?;
            let requirements = device.get_image_memory_requirements(image);
            let index = memory_type(
                memory,
                requirements.memory_type_bits,
                vk::MemoryPropertyFlags::DEVICE_LOCAL,
            )
            .or_else(|| {
                memory_type(
                    memory,
                    requirements.memory_type_bits,
                    vk::MemoryPropertyFlags::empty(),
                )
            });
            let Some(index) = index else {
                device.destroy_image(image, None);
                return Err(GooError::new("allocate goo image", "no memory type"));
            };
            let allocation = match device.allocate_memory(
                &vk::MemoryAllocateInfo::default()
                    .allocation_size(requirements.size)
                    .memory_type_index(index),
                None,
            ) {
                Ok(allocation) => allocation,
                Err(error) => {
                    device.destroy_image(image, None);
                    return Err(GooError::new("allocate goo image", error));
                }
            };
            self.memories.push(allocation);
            if let Err(error) = device.bind_image_memory(image, allocation, 0) {
                device.destroy_image(image, None);
                return Err(GooError::new("bind goo image", error));
            }
            let view = match device.create_image_view(
                &vk::ImageViewCreateInfo::default()
                    .image(image)
                    .view_type(vk::ImageViewType::TYPE_2D)
                    .format(STORAGE_FORMAT)
                    .subresource_range(COLOR_RANGE),
                None,
            ) {
                Ok(view) => view,
                Err(error) => {
                    device.destroy_image(image, None);
                    return Err(GooError::new("create goo image view", error));
                }
            };
            Ok((image, view))
        }
    }

    /// # Safety
    /// Called during creation; the buffer and its mapping belong to `self`.
    unsafe fn create_mapped_buffer(
        &mut self,
        memory: &vk::PhysicalDeviceMemoryProperties,
        size: u64,
        usage: vk::BufferUsageFlags,
    ) -> Result<(vk::Buffer, *mut u8), GooError> {
        let device = &self.device;
        // SAFETY: as in `create_image`; the memory stays mapped until Drop.
        unsafe {
            let buffer = device
                .create_buffer(
                    &vk::BufferCreateInfo::default()
                        .size(size)
                        .usage(usage)
                        .sharing_mode(vk::SharingMode::EXCLUSIVE),
                    None,
                )
                .map_err(|error| GooError::new("create goo buffer", error))?;
            let requirements = device.get_buffer_memory_requirements(buffer);
            let Some(index) = memory_type(
                memory,
                requirements.memory_type_bits,
                vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT,
            ) else {
                device.destroy_buffer(buffer, None);
                return Err(GooError::new(
                    "allocate goo buffer",
                    "no host-visible coherent memory type",
                ));
            };
            let allocation = match device.allocate_memory(
                &vk::MemoryAllocateInfo::default()
                    .allocation_size(requirements.size)
                    .memory_type_index(index),
                None,
            ) {
                Ok(allocation) => allocation,
                Err(error) => {
                    device.destroy_buffer(buffer, None);
                    return Err(GooError::new("allocate goo buffer", error));
                }
            };
            self.memories.push(allocation);
            let mapped = device
                .bind_buffer_memory(buffer, allocation, 0)
                .and_then(|()| {
                    device.map_memory(allocation, 0, vk::WHOLE_SIZE, vk::MemoryMapFlags::empty())
                });
            match mapped {
                Ok(pointer) => Ok((buffer, pointer.cast::<u8>())),
                Err(error) => {
                    device.destroy_buffer(buffer, None);
                    Err(GooError::new("map goo buffer", error))
                }
            }
        }
    }

    pub(crate) fn spec(&self) -> GooLayerSpec {
        self.spec
    }

    /// Revision of the atlas staged so far (0 = none).
    pub(crate) fn atlas_revision(&self) -> u64 {
        self.atlas_revision
    }

    fn slot_is_idle(&mut self, index: usize) -> Result<bool, GooError> {
        let slot = &mut self.slots[index];
        if !slot.submitted {
            return Ok(true);
        }
        // SAFETY: the fence belongs to this device.
        let signaled = unsafe { self.device.get_fence_status(slot.fence) }
            .map_err(|error| GooError::new("poll goo fence", error))?;
        if signaled {
            slot.submitted = false;
        }
        Ok(signaled)
    }

    fn all_slots_idle(&mut self) -> Result<bool, GooError> {
        for index in 0..FRAME_SLOTS {
            if !self.slot_is_idle(index)? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// True when the next render can be recorded immediately without waiting
    /// on the GPU. Atlas updates require all in-flight slots to finish reading
    /// the shared atlas image first; uniform-only updates only need the next
    /// slot in the double buffer.
    #[cfg_attr(not(target_os = "android"), allow(dead_code))]
    pub(crate) fn is_idle(&mut self) -> Result<bool, GooError> {
        if self.atlas_pending || !self.atlas_initialized {
            self.all_slots_idle()
        } else {
            self.slot_is_idle(self.next_slot)
        }
    }

    /// Stages a newer atlas for the next render.
    pub(crate) fn stage_atlas(&mut self, image: &OverlayImage) -> Result<AtlasStage, GooError> {
        if image.revision <= self.atlas_revision || image.revision == self.atlas_rejected {
            return Ok(AtlasStage::Unchanged);
        }
        if !image.matches(self.spec.atlas()) {
            self.atlas_rejected = image.revision;
            return Ok(AtlasStage::Rejected);
        }
        if !self.all_slots_idle()? {
            return Ok(AtlasStage::Busy);
        }
        let length = image.rgba.len();
        // SAFETY: the staging mapping holds the whole atlas (`matches` checked
        // the length) and no GPU work reads it (every slot is idle).
        unsafe {
            std::ptr::copy_nonoverlapping(image.rgba.as_ptr(), self.atlas_staging_bytes, length);
        }
        self.atlas_pending = true;
        self.atlas_revision = image.revision;
        Ok(AtlasStage::Staged)
    }

    /// The shader has to run: new uniforms, new atlas or another swizzle.
    pub(crate) fn needs_render(&self, uniforms: &GooUniforms, bgra: bool) -> bool {
        self.atlas_pending
            || !self.atlas_initialized
            || bgra != self.last_bgra
            || self.last_uniforms.as_ref() != Some(uniforms)
    }

    /// Counts a frame that reused the last image.
    #[cfg_attr(not(target_os = "android"), allow(dead_code))] // Used by the frame loop.
    pub(crate) fn note_unchanged(&mut self) {
        self.stats.unchanged = self.stats.unchanged.saturating_add(1);
    }

    /// Counts a frame skipped because the GPU was still busy.
    #[cfg_attr(not(target_os = "android"), allow(dead_code))] // Used by the frame loop.
    pub(crate) fn note_deferred(&mut self) {
        self.stats.deferred = self.stats.deferred.saturating_add(1);
    }

    /// Harvests completed timestamps from any idle slot (so static/final
    /// renders still appear in periodic summaries).
    #[cfg_attr(not(target_os = "android"), allow(dead_code))]
    pub(crate) fn harvest_timing_if_idle(&mut self) {
        for index in 0..FRAME_SLOTS {
            if self.slots[index].timing_pending && self.slot_is_idle(index).unwrap_or(false) {
                self.harvest_slot_timing(index);
            }
        }
    }

    /// Reads the timestamps of a completed slot into the stats.
    fn harvest_slot_timing(&mut self, index: usize) {
        let Some(period) = self.timestamp_period_ns else {
            return;
        };
        let slot = &mut self.slots[index];
        let Some(pool) = slot.timestamps else {
            return;
        };
        if !std::mem::take(&mut slot.timing_pending) {
            return;
        }
        let mut ticks = [0_u64; 2];
        // SAFETY: the pool belongs to this device and the submission that
        // wrote both queries has completed (caller checked the fence).
        let read = unsafe {
            self.device.get_query_pool_results(
                pool,
                0,
                &mut ticks,
                vk::QueryResultFlags::TYPE_64 | vk::QueryResultFlags::WAIT,
            )
        };
        if read.is_ok() && ticks[1] >= ticks[0] {
            let ns = (ticks[1] - ticks[0]) as f64 * period;
            self.stats.gpu_samples += 1;
            self.stats.gpu_ns_total += ns;
            self.stats.gpu_ns_max = self.stats.gpu_ns_max.max(ns);
        }
    }

    /// Runs the shader with `uniforms` and copies the result into `target`
    /// (`width × height`, 4 bytes per texel, same size as the layer), which
    /// ends in `target_use`. The caller has checked [`Self::is_idle`] and,
    /// for a swapchain, acquired and waited the image.
    pub(crate) fn render(
        &mut self,
        queue: vk::Queue,
        uniforms: &GooUniforms,
        target: vk::Image,
        target_use: TargetUse,
        bgra: bool,
    ) -> Result<(), GooError> {
        let slot_index = self.next_slot;
        self.harvest_slot_timing(slot_index);
        let mut uniform_bytes = [0u8; GOO_UNIFORM_WORDS * 4];
        uniforms.write_le_bytes(&mut uniform_bytes);
        let pipeline = if uniforms.has_wave() {
            self.wave_pipeline
        } else {
            self.pipeline
        };
        let slot = &self.slots[slot_index];
        // SAFETY: the uniform mapping holds UNIFORM_BYTES and the previous
        // render on this slot has finished (fence signaled, checked by caller).
        unsafe {
            std::ptr::copy_nonoverlapping(
                uniform_bytes.as_ptr(),
                slot.uniform_bytes,
                uniform_bytes.len(),
            );
        }
        let device = &self.device;
        let command = slot.command;
        let output_image = slot.output;
        let descriptor_set = slot.descriptor_set;
        let fence = slot.fence;
        let timestamps = slot.timestamps;
        let (width, height) = (self.spec.width, self.spec.height);
        let atlas_extent = vk::Extent3D {
            width: self.spec.atlas_width,
            height: self.spec.atlas_height,
            depth: 1,
        };
        let mut push = [0u8; 16];
        push[0..4].copy_from_slice(&width.to_le_bytes());
        push[4..8].copy_from_slice(&height.to_le_bytes());
        push[8..12].copy_from_slice(&u32::from(bgra).to_le_bytes());
        let barrier = |image: vk::Image,
                       old: vk::ImageLayout,
                       new: vk::ImageLayout,
                       src: vk::AccessFlags,
                       dst: vk::AccessFlags| {
            vk::ImageMemoryBarrier::default()
                .src_access_mask(src)
                .dst_access_mask(dst)
                .old_layout(old)
                .new_layout(new)
                .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .image(image)
                .subresource_range(COLOR_RANGE)
        };
        // SAFETY: the slot's command buffer and fence are idle (checked by the
        // caller), every handle belongs to `device`, and the barriers move
        // each image from its known layout. The target was acquired by the
        // caller and is not used by anything else until the fence signals.
        let recorded = unsafe {
            device
                .reset_command_buffer(command, vk::CommandBufferResetFlags::empty())
                .and_then(|()| {
                    device.begin_command_buffer(
                        command,
                        &vk::CommandBufferBeginInfo::default()
                            .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
                    )
                })
                .and_then(|()| {
                    if let Some(pool) = timestamps {
                        device.cmd_reset_query_pool(command, pool, 0, 2);
                    }
                    if self.atlas_pending || !self.atlas_initialized {
                        let (old, src) = if self.atlas_initialized {
                            (
                                vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
                                vk::AccessFlags::SHADER_READ,
                            )
                        } else {
                            (vk::ImageLayout::UNDEFINED, vk::AccessFlags::empty())
                        };
                        device.cmd_pipeline_barrier(
                            command,
                            vk::PipelineStageFlags::COMPUTE_SHADER,
                            vk::PipelineStageFlags::TRANSFER,
                            vk::DependencyFlags::empty(),
                            &[],
                            &[],
                            &[barrier(
                                self.atlas,
                                old,
                                vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                                src,
                                vk::AccessFlags::TRANSFER_WRITE,
                            )],
                        );
                        if self.atlas_pending {
                            device.cmd_copy_buffer_to_image(
                                command,
                                self.atlas_staging,
                                self.atlas,
                                vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                                &[vk::BufferImageCopy {
                                    buffer_offset: 0,
                                    buffer_row_length: 0,
                                    buffer_image_height: 0,
                                    image_subresource: COLOR_LAYERS,
                                    image_offset: vk::Offset3D::default(),
                                    image_extent: atlas_extent,
                                }],
                            );
                        } else {
                            device.cmd_clear_color_image(
                                command,
                                self.atlas,
                                vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                                &vk::ClearColorValue { float32: [0.0; 4] },
                                &[COLOR_RANGE],
                            );
                        }
                        device.cmd_pipeline_barrier(
                            command,
                            vk::PipelineStageFlags::TRANSFER,
                            vk::PipelineStageFlags::COMPUTE_SHADER,
                            vk::DependencyFlags::empty(),
                            &[],
                            &[],
                            &[barrier(
                                self.atlas,
                                vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                                vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
                                vk::AccessFlags::TRANSFER_WRITE,
                                vk::AccessFlags::SHADER_READ,
                            )],
                        );
                    }
                    // The previous copy out of this slot's storage image has
                    // finished (fence), so its contents can be discarded.
                    device.cmd_pipeline_barrier(
                        command,
                        vk::PipelineStageFlags::TOP_OF_PIPE,
                        vk::PipelineStageFlags::COMPUTE_SHADER,
                        vk::DependencyFlags::empty(),
                        &[],
                        &[],
                        &[barrier(
                            output_image,
                            vk::ImageLayout::UNDEFINED,
                            vk::ImageLayout::GENERAL,
                            vk::AccessFlags::empty(),
                            vk::AccessFlags::SHADER_WRITE,
                        )],
                    );
                    device.cmd_bind_pipeline(command, vk::PipelineBindPoint::COMPUTE, pipeline);
                    device.cmd_bind_descriptor_sets(
                        command,
                        vk::PipelineBindPoint::COMPUTE,
                        self.pipeline_layout,
                        0,
                        &[descriptor_set],
                        &[],
                    );
                    device.cmd_push_constants(
                        command,
                        self.pipeline_layout,
                        vk::ShaderStageFlags::COMPUTE,
                        0,
                        &push,
                    );
                    if let Some(pool) = timestamps {
                        device.cmd_write_timestamp(
                            command,
                            vk::PipelineStageFlags::COMPUTE_SHADER,
                            pool,
                            0,
                        );
                    }
                    device.cmd_dispatch(
                        command,
                        width.div_ceil(GOO_WORKGROUP),
                        height.div_ceil(GOO_WORKGROUP),
                        1,
                    );
                    if let Some(pool) = timestamps {
                        device.cmd_write_timestamp(
                            command,
                            vk::PipelineStageFlags::COMPUTE_SHADER,
                            pool,
                            1,
                        );
                    }
                    device.cmd_pipeline_barrier(
                        command,
                        vk::PipelineStageFlags::COMPUTE_SHADER,
                        vk::PipelineStageFlags::TRANSFER,
                        vk::DependencyFlags::empty(),
                        &[],
                        &[],
                        &[
                            barrier(
                                output_image,
                                vk::ImageLayout::GENERAL,
                                vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                                vk::AccessFlags::SHADER_WRITE,
                                vk::AccessFlags::TRANSFER_READ,
                            ),
                            barrier(
                                target,
                                vk::ImageLayout::UNDEFINED,
                                vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                                vk::AccessFlags::empty(),
                                vk::AccessFlags::TRANSFER_WRITE,
                            ),
                        ],
                    );
                    device.cmd_copy_image(
                        command,
                        output_image,
                        vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                        target,
                        vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                        &[vk::ImageCopy {
                            src_subresource: COLOR_LAYERS,
                            src_offset: vk::Offset3D::default(),
                            dst_subresource: COLOR_LAYERS,
                            dst_offset: vk::Offset3D::default(),
                            extent: vk::Extent3D {
                                width,
                                height,
                                depth: 1,
                            },
                        }],
                    );
                    device.cmd_pipeline_barrier(
                        command,
                        vk::PipelineStageFlags::TRANSFER,
                        target_use.stage,
                        vk::DependencyFlags::empty(),
                        &[],
                        &[],
                        &[barrier(
                            target,
                            vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                            target_use.layout,
                            vk::AccessFlags::TRANSFER_WRITE,
                            target_use.access,
                        )],
                    );
                    device.end_command_buffer(command)
                })
                .and_then(|()| {
                    // Reset fence only right before submission so recording
                    // errors never leave an unsignaled fence behind.
                    device.reset_fences(&[fence])
                })
                .and_then(|()| {
                    let commands = [command];
                    device.queue_submit(
                        queue,
                        &[vk::SubmitInfo::default().command_buffers(&commands)],
                        fence,
                    )
                })
        };
        recorded.map_err(|error| GooError::new("submit goo render", error))?;
        let slot = &mut self.slots[slot_index];
        slot.submitted = true;
        slot.timing_pending = slot.timestamps.is_some();
        self.next_slot = (slot_index + 1) % FRAME_SLOTS;
        if self.atlas_pending {
            self.stats.atlas_uploads = self.stats.atlas_uploads.saturating_add(1);
        }
        self.atlas_pending = false;
        self.atlas_initialized = true;
        self.last_uniforms = Some(*uniforms);
        self.last_bgra = bgra;
        self.stats.renders = self.stats.renders.saturating_add(1);
        Ok(())
    }

    /// Waits for every in-flight render and reads its timing (tests).
    #[cfg(test)]
    pub(crate) fn wait_idle(&mut self, timeout_ns: u64) -> Result<(), GooError> {
        let fences: Vec<vk::Fence> = self
            .slots
            .iter()
            .filter(|slot| slot.submitted && slot.fence != vk::Fence::null())
            .map(|slot| slot.fence)
            .collect();
        if !fences.is_empty() {
            // SAFETY: every fence belongs to this device.
            unsafe { self.device.wait_for_fences(&fences, true, timeout_ns) }
                .map_err(|error| GooError::new("wait goo fence", error))?;
        }
        for index in 0..FRAME_SLOTS {
            self.slots[index].submitted = false;
            self.harvest_slot_timing(index);
        }
        Ok(())
    }
}

impl Drop for GooCanvas {
    fn drop(&mut self) {
        // SAFETY: every handle was created on `self.device` (null handles are
        // ignored). Waiting for all submitted fences ends any render still
        // using them; on timeout we wait for the device to go idle before
        // destroying resources.
        unsafe {
            let fences: Vec<vk::Fence> = self
                .slots
                .iter()
                .filter(|slot| slot.submitted && slot.fence != vk::Fence::null())
                .map(|slot| slot.fence)
                .collect();
            if !fences.is_empty()
                && self
                    .device
                    .wait_for_fences(&fences, true, 1_000_000_000)
                    .is_err()
            {
                let _ = self.device.device_wait_idle();
            }
            for slot in &mut self.slots {
                if let Some(pool) = slot.timestamps.take() {
                    self.device.destroy_query_pool(pool, None);
                }
                self.device.destroy_fence(slot.fence, None);
                self.device.destroy_buffer(slot.uniform_buffer, None);
                self.device.destroy_image_view(slot.output_view, None);
                self.device.destroy_image(slot.output, None);
            }
            self.device.destroy_command_pool(self.command_pool, None);
            self.device
                .destroy_descriptor_pool(self.descriptor_pool, None);
            self.device.destroy_buffer(self.atlas_staging, None);
            self.device.destroy_image_view(self.atlas_view, None);
            self.device.destroy_image(self.atlas, None);
            // Freeing mapped memory unmaps it implicitly.
            for memory in self.memories.drain(..) {
                self.device.free_memory(memory, None);
            }
        }
    }
}

fn memory_type(
    memory: &vk::PhysicalDeviceMemoryProperties,
    type_bits: u32,
    wanted: vk::MemoryPropertyFlags,
) -> Option<u32> {
    memory.memory_types[..memory.memory_type_count as usize]
        .iter()
        .enumerate()
        .find(|(index, memory_type)| {
            type_bits & (1_u32 << index) != 0 && memory_type.property_flags.contains(wanted)
        })
        .map(|(index, _)| index as u32)
}

#[cfg(test)]
mod goo_gpu {
    //! Runs the shader on the PC's GPU and compares it with the CPU reference.
    //! Skipped (with a note) when the host has no Vulkan device.

    use super::*;
    use snail_ui::{demo, Appearance, Canvas};

    struct Host {
        _entry: ash::Entry,
        instance: ash::Instance,
        device: ash::Device,
        queue: vk::Queue,
        family: u32,
        memory: vk::PhysicalDeviceMemoryProperties,
        timestamp_period: Option<f32>,
        name: String,
    }

    impl Host {
        fn new() -> Option<Self> {
            // SAFETY: loading the system Vulkan loader and creating a plain
            // instance and device; everything is destroyed in Drop.
            unsafe {
                let entry = ash::Entry::load().ok()?;
                let app =
                    vk::ApplicationInfo::default().api_version(vk::make_api_version(0, 1, 1, 0));
                let instance = entry
                    .create_instance(
                        &vk::InstanceCreateInfo::default().application_info(&app),
                        None,
                    )
                    .ok()?;
                let found = instance
                    .enumerate_physical_devices()
                    .ok()?
                    .into_iter()
                    .find_map(|physical| {
                        instance
                            .get_physical_device_queue_family_properties(physical)
                            .iter()
                            .position(|family| family.queue_flags.contains(vk::QueueFlags::COMPUTE))
                            .map(|family| (physical, family as u32))
                    });
                let Some((physical, family)) = found else {
                    instance.destroy_instance(None);
                    return None;
                };
                let priorities = [1.0];
                let queues = [vk::DeviceQueueCreateInfo::default()
                    .queue_family_index(family)
                    .queue_priorities(&priorities)];
                let Ok(device) = instance.create_device(
                    physical,
                    &vk::DeviceCreateInfo::default().queue_create_infos(&queues),
                    None,
                ) else {
                    instance.destroy_instance(None);
                    return None;
                };
                let properties = instance.get_physical_device_properties(physical);
                let valid_bits = instance.get_physical_device_queue_family_properties(physical)
                    [family as usize]
                    .timestamp_valid_bits;
                let name = properties
                    .device_name_as_c_str()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_default();
                Some(Self {
                    queue: device.get_device_queue(family, 0),
                    memory: instance.get_physical_device_memory_properties(physical),
                    timestamp_period: (valid_bits > 0)
                        .then_some(properties.limits.timestamp_period),
                    _entry: entry,
                    instance,
                    device,
                    family,
                    name,
                })
            }
        }

        /// Renders `uniforms` with `atlas` into a fresh image and reads it back.
        fn render(
            &self,
            canvas: &mut GooCanvas,
            uniforms: &GooUniforms,
            bgra: bool,
        ) -> Vec<[u8; 4]> {
            let spec = canvas.spec();
            let device = &self.device;
            // SAFETY: test-only objects on the live device, destroyed below
            // after the queue is idle.
            unsafe {
                let mut owner =
                    GooCanvasScratch::new(device, &self.memory, spec.width, spec.height);
                canvas
                    .render(
                        self.queue,
                        uniforms,
                        owner.image,
                        TargetUse {
                            layout: vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                            access: vk::AccessFlags::TRANSFER_READ,
                            stage: vk::PipelineStageFlags::TRANSFER,
                        },
                        bgra,
                    )
                    .unwrap();
                canvas.wait_idle(5_000_000_000).unwrap();
                owner.read_back(device, self.queue, self.family)
            }
        }
    }

    impl Drop for Host {
        fn drop(&mut self) {
            // SAFETY: every child object was destroyed before (canvases and
            // scratch images live inside the test functions).
            unsafe {
                let _ = self.device.device_wait_idle();
                self.device.destroy_device(None);
                self.instance.destroy_instance(None);
            }
        }
    }

    /// A target image plus a host buffer to read it back.
    struct GooCanvasScratch {
        device: ash::Device,
        image: vk::Image,
        buffer: vk::Buffer,
        memories: Vec<vk::DeviceMemory>,
        width: u32,
        height: u32,
        bytes: *mut u8,
    }

    impl GooCanvasScratch {
        unsafe fn new(
            device: &ash::Device,
            memory: &vk::PhysicalDeviceMemoryProperties,
            width: u32,
            height: u32,
        ) -> Self {
            // SAFETY: plain creation on a live device; Drop releases it all.
            unsafe {
                let image = device
                    .create_image(
                        &vk::ImageCreateInfo::default()
                            .image_type(vk::ImageType::TYPE_2D)
                            .format(vk::Format::R8G8B8A8_UNORM)
                            .extent(vk::Extent3D {
                                width,
                                height,
                                depth: 1,
                            })
                            .mip_levels(1)
                            .array_layers(1)
                            .samples(vk::SampleCountFlags::TYPE_1)
                            .tiling(vk::ImageTiling::OPTIMAL)
                            .usage(
                                vk::ImageUsageFlags::TRANSFER_DST
                                    | vk::ImageUsageFlags::TRANSFER_SRC,
                            )
                            .initial_layout(vk::ImageLayout::UNDEFINED),
                        None,
                    )
                    .unwrap();
                let requirements = device.get_image_memory_requirements(image);
                let image_memory = device
                    .allocate_memory(
                        &vk::MemoryAllocateInfo::default()
                            .allocation_size(requirements.size)
                            .memory_type_index(
                                memory_type(
                                    memory,
                                    requirements.memory_type_bits,
                                    vk::MemoryPropertyFlags::empty(),
                                )
                                .unwrap(),
                            ),
                        None,
                    )
                    .unwrap();
                device.bind_image_memory(image, image_memory, 0).unwrap();
                let size = u64::from(width) * u64::from(height) * 4;
                let buffer = device
                    .create_buffer(
                        &vk::BufferCreateInfo::default()
                            .size(size)
                            .usage(vk::BufferUsageFlags::TRANSFER_DST),
                        None,
                    )
                    .unwrap();
                let requirements = device.get_buffer_memory_requirements(buffer);
                let buffer_memory = device
                    .allocate_memory(
                        &vk::MemoryAllocateInfo::default()
                            .allocation_size(requirements.size)
                            .memory_type_index(
                                memory_type(
                                    memory,
                                    requirements.memory_type_bits,
                                    vk::MemoryPropertyFlags::HOST_VISIBLE
                                        | vk::MemoryPropertyFlags::HOST_COHERENT,
                                )
                                .unwrap(),
                            ),
                        None,
                    )
                    .unwrap();
                device.bind_buffer_memory(buffer, buffer_memory, 0).unwrap();
                let bytes = device
                    .map_memory(
                        buffer_memory,
                        0,
                        vk::WHOLE_SIZE,
                        vk::MemoryMapFlags::empty(),
                    )
                    .unwrap()
                    .cast::<u8>();
                Self {
                    device: device.clone(),
                    image,
                    buffer,
                    memories: vec![image_memory, buffer_memory],
                    width,
                    height,
                    bytes,
                }
            }
        }

        unsafe fn read_back(
            &mut self,
            device: &ash::Device,
            queue: vk::Queue,
            family: u32,
        ) -> Vec<[u8; 4]> {
            // SAFETY: one-shot copy on the live device, waited before reading.
            unsafe {
                let pool = device
                    .create_command_pool(
                        &vk::CommandPoolCreateInfo::default().queue_family_index(family),
                        None,
                    )
                    .unwrap();
                let command = device
                    .allocate_command_buffers(
                        &vk::CommandBufferAllocateInfo::default()
                            .command_pool(pool)
                            .command_buffer_count(1),
                    )
                    .unwrap()[0];
                device
                    .begin_command_buffer(command, &vk::CommandBufferBeginInfo::default())
                    .unwrap();
                device.cmd_copy_image_to_buffer(
                    command,
                    self.image,
                    vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                    self.buffer,
                    &[vk::BufferImageCopy {
                        buffer_offset: 0,
                        buffer_row_length: 0,
                        buffer_image_height: 0,
                        image_subresource: COLOR_LAYERS,
                        image_offset: vk::Offset3D::default(),
                        image_extent: vk::Extent3D {
                            width: self.width,
                            height: self.height,
                            depth: 1,
                        },
                    }],
                );
                device.end_command_buffer(command).unwrap();
                let commands = [command];
                device
                    .queue_submit(
                        queue,
                        &[vk::SubmitInfo::default().command_buffers(&commands)],
                        vk::Fence::null(),
                    )
                    .unwrap();
                device.queue_wait_idle(queue).unwrap();
                device.destroy_command_pool(pool, None);
                let length = (self.width * self.height) as usize;
                std::slice::from_raw_parts(self.bytes.cast::<[u8; 4]>(), length).to_vec()
            }
        }
    }

    impl Drop for GooCanvasScratch {
        fn drop(&mut self) {
            // SAFETY: the queue was idle after `read_back`.
            unsafe {
                self.device.destroy_buffer(self.buffer, None);
                self.device.destroy_image(self.image, None);
                for memory in self.memories.drain(..) {
                    self.device.free_memory(memory, None);
                }
            }
        }
    }

    /// Pixels whose largest channel difference exceeds `step`, and the
    /// largest difference.
    fn compare(gpu: &[[u8; 4]], cpu: &[[u8; 4]], step: u8) -> (usize, u8) {
        let mut worst = 0;
        let mut off = 0;
        for (a, b) in gpu.iter().zip(cpu) {
            let difference = (0..4).map(|c| a[c].abs_diff(b[c])).max().unwrap_or(0);
            worst = worst.max(difference);
            if difference > step {
                off += 1;
            }
        }
        (off, worst)
    }

    #[test]
    fn shader_matches_the_cpu_reference() {
        let Some(host) = Host::new() else {
            eprintln!("goo_gpu: no Vulkan device on this host; skipped");
            return;
        };
        let program = GooProgram::create(&host.device).expect("goo pipeline");
        let (width, height) = demo::ROCIO_SIZE;
        let (atlas_width, atlas_height) = demo::ROCIO_ATLAS_SIZE;
        let spec = GooLayerSpec {
            width,
            height,
            atlas_width,
            atlas_height,
        };
        let mut canvas = GooCanvas::create(
            &host.device,
            &host.memory,
            host.family,
            &program,
            spec,
            host.timestamp_period,
        )
        .expect("goo canvas");
        for (revision, appearance) in (1..).zip(Appearance::ALL) {
            for seconds in [0.0, 1.7] {
                let (scene, atlas) = demo::rocio_scene(appearance, seconds);
                let mut reference = Canvas::new(width, height);
                reference.goo_scene(&scene, &atlas);
                let image = OverlayImage {
                    width: atlas_width,
                    height: atlas_height,
                    revision: revision * 2 + u64::from(seconds > 0.0),
                    rgba: atlas.as_bytes().to_vec(),
                };
                assert_eq!(canvas.stage_atlas(&image).unwrap(), AtlasStage::Staged);
                let uniforms = scene.uniforms();
                assert!(canvas.needs_render(&uniforms, false));
                let gpu = host.render(&mut canvas, &uniforms, false);
                let (off, worst) = compare(&gpu, reference.pixels(), 2);
                let share = off as f64 / gpu.len() as f64;
                eprintln!(
                    "goo_gpu {} {} t={seconds}: {off} px differ by more than 2 ({:.4} %), worst {worst}",
                    host.name,
                    appearance.key(),
                    share * 100.0
                );
                assert!(
                    share < 0.001,
                    "{} t={seconds}: {off} px off",
                    appearance.key()
                );
                assert!(
                    !canvas.needs_render(&uniforms, false),
                    "same scene: no work"
                );
            }
            // Halfway through the wave to the next appearance (BUB-8), on the
            // atlas staged last: both styles and the soft front.
            let next = Appearance::ALL[(revision as usize) % Appearance::ALL.len()];
            let (mut scene, atlas) = demo::rocio_scene(appearance, 1.7);
            scene.wave = Some(snail_ui::GooWave {
                next: next.liquid(),
                center: snail_ui::Point::new(width as f32 * 0.62, height as f32 * 0.5),
                radius: width as f32 * 0.3,
                softness: 28.0,
            });
            let mut reference = Canvas::new(width, height);
            reference.goo_scene(&scene, &atlas);
            let uniforms = scene.uniforms();
            assert!(canvas.needs_render(&uniforms, false));
            let gpu = host.render(&mut canvas, &uniforms, false);
            let (off, worst) = compare(&gpu, reference.pixels(), 2);
            let share = off as f64 / gpu.len() as f64;
            eprintln!(
                "goo_gpu {} {}→{} wave: {off} px differ by more than 2 ({:.4} %), worst {worst}",
                host.name,
                appearance.key(),
                next.key(),
                share * 100.0
            );
            assert!(share < 0.001, "{} wave: {off} px off", appearance.key());
        }

        // BGRA swapchains get the red and blue bytes swapped.
        let (scene, _) = demo::rocio_scene(Appearance::Nacar, 0.0);
        let uniforms = scene.uniforms();
        assert!(canvas.needs_render(&uniforms, true));
        let rgba = host.render(&mut canvas, &uniforms, false);
        let bgra = host.render(&mut canvas, &uniforms, true);
        assert!(rgba
            .iter()
            .zip(&bgra)
            .all(|(a, b)| [a[2], a[1], a[0], a[3]] == *b));

        if host.timestamp_period.is_some() {
            let mean = canvas.stats.gpu_ms_mean().expect("timestamps read");
            eprintln!(
                "goo_gpu {}: {} renders, dispatch {mean:.3} ms mean, {:.3} ms max",
                host.name,
                canvas.stats.renders,
                canvas.stats.gpu_ns_max / 1e6
            );
        }
        assert_eq!(canvas.stats.atlas_uploads, 8);
        drop(canvas);
        drop(program);
    }

    #[test]
    fn oversized_or_stale_atlases_are_not_staged() {
        let Some(host) = Host::new() else {
            eprintln!("goo_gpu: no Vulkan device on this host; skipped");
            return;
        };
        let program = GooProgram::create(&host.device).expect("goo pipeline");
        let spec = GooLayerSpec {
            width: 64,
            height: 32,
            atlas_width: 16,
            atlas_height: 16,
        };
        let mut canvas = GooCanvas::create(
            &host.device,
            &host.memory,
            host.family,
            &program,
            spec,
            None,
        )
        .unwrap();
        let image = |revision, width| OverlayImage {
            width,
            height: 16,
            revision,
            rgba: vec![255; width as usize * 16 * 4],
        };
        assert_eq!(
            canvas.stage_atlas(&image(1, 32)).unwrap(),
            AtlasStage::Rejected
        );
        assert_eq!(
            canvas.stage_atlas(&image(1, 32)).unwrap(),
            AtlasStage::Unchanged
        );
        assert_eq!(
            canvas.stage_atlas(&image(2, 16)).unwrap(),
            AtlasStage::Staged
        );
        assert_eq!(
            canvas.stage_atlas(&image(2, 16)).unwrap(),
            AtlasStage::Unchanged
        );
        assert_eq!(canvas.atlas_revision(), 2);
        // An empty scene renders transparent and needs no second run.
        let empty =
            snail_ui::GooScene::new(snail_ui::GooField::new(4.0), Appearance::Nacar.liquid())
                .uniforms();
        let pixels = host.render(&mut canvas, &empty, false);
        assert!(pixels.iter().all(|pixel| *pixel == [0; 4]));
        assert!(!canvas.needs_render(&empty, false));
        assert!(GooCanvas::create(
            &host.device,
            &host.memory,
            host.family,
            &program,
            GooLayerSpec { width: 0, ..spec },
            None
        )
        .is_err());
        drop(canvas);
        drop(program);
    }
}
