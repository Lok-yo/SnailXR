//! Vulkan side of the headset synthesis of SSW (plan PR-8, RFC-0007 §1,
//! ADR-0011).
//!
//! [`SswWarpProgram`] replaces the decoded→swapchain blit on refreshes
//! without a new real frame: it draws, per eye, one quad per motion block
//! whose corners move by `ratio` times the mean vector of the adjacent
//! confident blocks, sampling the frame on screen where each corner came
//! from. The mesh is generated in the vertex shader from `gl_VertexIndex` and
//! the field (one `u32` per block) is the only per-frame upload. A last
//! full-eye quad behind the mesh keeps the original pixels wherever the mesh
//! does not land, so the output matches `snail_ssw::mesh_warp` (the CPU
//! reference), which the PC test checks on the host GPU.
//!
//! The program never waits on the GPU: the caller records into its own
//! command buffer for a swapchain image whose previous submission is done.
//! There is no OpenXR and no logging here, so the PC test runs the same code.

use std::fmt;
use std::io::Cursor;

use ash::vk;
use snail_ssw::{MotionField, MAX_GRID_DIM};

const VERTEX_SPV: &[u8] = include_bytes!("../shaders/ssw_warp.vert.spv");
const FRAGMENT_SPV: &[u8] = include_bytes!("../shaders/ssw_warp.frag.spv");
const DEPTH_FORMAT: vk::Format = vk::Format::D16_UNORM;
/// Largest field: two eyes of 160×160 blocks, one word each.
const MAX_FIELD_WORDS: usize = 2 * MAX_GRID_DIM as usize * MAX_GRID_DIM as usize;
const FIELD_BYTES: u64 = (MAX_FIELD_WORDS * 4) as u64;
const PUSH_BYTES: usize = 48;
const COLOR_LAYER_RANGE: fn(u32) -> vk::ImageSubresourceRange = |layer| vk::ImageSubresourceRange {
    aspect_mask: vk::ImageAspectFlags::COLOR,
    base_mip_level: 0,
    level_count: 1,
    base_array_layer: layer,
    layer_count: 1,
};

/// A Vulkan failure with the step that failed.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct WarpError {
    step: &'static str,
    detail: String,
}

impl WarpError {
    fn new(step: &'static str, detail: impl fmt::Display) -> Self {
        Self {
            step,
            detail: detail.to_string(),
        }
    }
}

impl fmt::Display for WarpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "SSW warp: {}: {}", self.step, self.detail)
    }
}

impl std::error::Error for WarpError {}

/// The frame on screen, as the blit would read it.
#[derive(Clone, Copy)]
pub(crate) struct WarpSource {
    /// Monotonic allocation ID of `image` (prevents `vk::Image` handle ABA).
    pub(crate) source_id: u64,
    /// Side-by-side image in `TRANSFER_SRC_OPTIMAL`; it is left that way.
    pub(crate) image: vk::Image,
    /// 2D color view of `image`, owned by the caller for the submission's lifetime.
    pub(crate) image_view: vk::ImageView,
    /// Its size.
    pub(crate) extent: vk::Extent2D,
    /// `[x0, x1)` of each eye inside the image.
    pub(crate) eye_x: [(i32, i32); 2],
}

/// One swapchain image: its two eye layers and the per-image field buffer.
struct Slot {
    color_views: [vk::ImageView; 2],
    framebuffers: [vk::Framebuffer; 2],
    buffer: vk::Buffer,
    memory: vk::DeviceMemory,
    mapped: *mut u32,
    descriptor_set: vk::DescriptorSet,
    /// Allocation ID of the source image view currently bound in `descriptor_set`.
    source_id: Option<u64>,
    /// Timestamps were written by the last recording of this slot.
    timing_pending: bool,
}

/// The mesh-warp pipeline for one swapchain (format, size, images).
pub(crate) struct SswWarpProgram {
    device: ash::Device,
    render_pass: vk::RenderPass,
    set_layout: vk::DescriptorSetLayout,
    pipeline_layout: vk::PipelineLayout,
    pipeline: vk::Pipeline,
    shaders: [vk::ShaderModule; 2],
    sampler: vk::Sampler,
    descriptor_pool: vk::DescriptorPool,
    depth_image: vk::Image,
    depth_memory: vk::DeviceMemory,
    depth_view: vk::ImageView,
    extent: vk::Extent2D,
    slots: Vec<Slot>,
    query_pool: vk::QueryPool,
    /// `(ns per timestamp tick, valid bit width)` when the queue supports timestamps.
    timestamp_timing: Option<(f32, u32)>,
}

// SAFETY: the mapped pointers belong to memory owned by this program and are
// only touched through `&mut self`; Vulkan handles are plain integers.
unsafe impl Send for SswWarpProgram {}

impl fmt::Debug for SswWarpProgram {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SswWarpProgram")
            .field("extent", &(self.extent.width, self.extent.height))
            .field("slots", &self.slots.len())
            .finish_non_exhaustive()
    }
}

fn memory_type(
    memory: &vk::PhysicalDeviceMemoryProperties,
    bits: u32,
    wanted: vk::MemoryPropertyFlags,
) -> Option<u32> {
    (0..memory.memory_type_count).find(|&index| {
        bits & (1 << index) != 0
            && memory.memory_types[index as usize]
                .property_flags
                .contains(wanted)
    })
}

impl SswWarpProgram {
    /// Builds the pipeline for `images` (each with two layers, one per eye)
    /// of `format` and `extent`. `timestamp_timing` (`(period_ns, valid_bits)`)
    /// enables GPU timing.
    ///
    /// # Safety
    /// `device` is live and `images` are its images with
    /// `COLOR_ATTACHMENT` usage; they outlive the program.
    pub(crate) unsafe fn new(
        device: &ash::Device,
        memory: &vk::PhysicalDeviceMemoryProperties,
        format: vk::Format,
        extent: vk::Extent2D,
        images: &[vk::Image],
        filter: vk::Filter,
        timestamp_timing: Option<(f32, u32)>,
    ) -> Result<Self, WarpError> {
        let mut program = Self {
            device: device.clone(),
            render_pass: vk::RenderPass::null(),
            set_layout: vk::DescriptorSetLayout::null(),
            pipeline_layout: vk::PipelineLayout::null(),
            pipeline: vk::Pipeline::null(),
            shaders: [vk::ShaderModule::null(); 2],
            sampler: vk::Sampler::null(),
            descriptor_pool: vk::DescriptorPool::null(),
            depth_image: vk::Image::null(),
            depth_memory: vk::DeviceMemory::null(),
            depth_view: vk::ImageView::null(),
            extent,
            slots: Vec::with_capacity(images.len()),
            query_pool: vk::QueryPool::null(),
            timestamp_timing: timestamp_timing.filter(|&(_, bits)| bits > 0),
        };
        // SAFETY: every object is created on `device`; on error `program`
        // drops and destroys whatever was created so far.
        unsafe {
            program.create_pipeline(format, filter)?;
            program.create_depth(memory)?;
            program.create_slots(memory, format, images)?;
        }
        Ok(program)
    }

    unsafe fn create_pipeline(
        &mut self,
        format: vk::Format,
        filter: vk::Filter,
    ) -> Result<(), WarpError> {
        let device = &self.device;
        // SAFETY: plain object creation on a live device (see `new`).
        unsafe {
            let attachments = [
                vk::AttachmentDescription::default()
                    .format(format)
                    .samples(vk::SampleCountFlags::TYPE_1)
                    .load_op(vk::AttachmentLoadOp::DONT_CARE)
                    .store_op(vk::AttachmentStoreOp::STORE)
                    .initial_layout(vk::ImageLayout::UNDEFINED)
                    .final_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL),
                vk::AttachmentDescription::default()
                    .format(DEPTH_FORMAT)
                    .samples(vk::SampleCountFlags::TYPE_1)
                    .load_op(vk::AttachmentLoadOp::CLEAR)
                    .store_op(vk::AttachmentStoreOp::DONT_CARE)
                    .stencil_load_op(vk::AttachmentLoadOp::DONT_CARE)
                    .stencil_store_op(vk::AttachmentStoreOp::DONT_CARE)
                    .initial_layout(vk::ImageLayout::UNDEFINED)
                    .final_layout(vk::ImageLayout::DEPTH_STENCIL_ATTACHMENT_OPTIMAL),
            ];
            let color = [vk::AttachmentReference {
                attachment: 0,
                layout: vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL,
            }];
            let depth = vk::AttachmentReference {
                attachment: 1,
                layout: vk::ImageLayout::DEPTH_STENCIL_ATTACHMENT_OPTIMAL,
            };
            let subpass = [vk::SubpassDescription::default()
                .pipeline_bind_point(vk::PipelineBindPoint::GRAPHICS)
                .color_attachments(&color)
                .depth_stencil_attachment(&depth)];
            // The depth image is shared by both eyes and every frame: order
            // its clears after the previous pass's tests.
            let dependency = [vk::SubpassDependency::default()
                .src_subpass(vk::SUBPASS_EXTERNAL)
                .dst_subpass(0)
                .src_stage_mask(
                    vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT
                        | vk::PipelineStageFlags::EARLY_FRAGMENT_TESTS
                        | vk::PipelineStageFlags::LATE_FRAGMENT_TESTS,
                )
                .src_access_mask(vk::AccessFlags::DEPTH_STENCIL_ATTACHMENT_WRITE)
                .dst_stage_mask(
                    vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT
                        | vk::PipelineStageFlags::EARLY_FRAGMENT_TESTS
                        | vk::PipelineStageFlags::LATE_FRAGMENT_TESTS,
                )
                .dst_access_mask(
                    vk::AccessFlags::COLOR_ATTACHMENT_WRITE
                        | vk::AccessFlags::DEPTH_STENCIL_ATTACHMENT_READ
                        | vk::AccessFlags::DEPTH_STENCIL_ATTACHMENT_WRITE,
                )];
            self.render_pass = device
                .create_render_pass(
                    &vk::RenderPassCreateInfo::default()
                        .attachments(&attachments)
                        .subpasses(&subpass)
                        .dependencies(&dependency),
                    None,
                )
                .map_err(|e| WarpError::new("create render pass", e))?;

            let bindings = [
                vk::DescriptorSetLayoutBinding::default()
                    .binding(0)
                    .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                    .descriptor_count(1)
                    .stage_flags(vk::ShaderStageFlags::FRAGMENT),
                vk::DescriptorSetLayoutBinding::default()
                    .binding(1)
                    .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
                    .descriptor_count(1)
                    .stage_flags(vk::ShaderStageFlags::VERTEX),
            ];
            self.set_layout = device
                .create_descriptor_set_layout(
                    &vk::DescriptorSetLayoutCreateInfo::default().bindings(&bindings),
                    None,
                )
                .map_err(|e| WarpError::new("create descriptor set layout", e))?;
            let set_layouts = [self.set_layout];
            let push = [vk::PushConstantRange::default()
                .stage_flags(vk::ShaderStageFlags::VERTEX)
                .size(PUSH_BYTES as u32)];
            self.pipeline_layout = device
                .create_pipeline_layout(
                    &vk::PipelineLayoutCreateInfo::default()
                        .set_layouts(&set_layouts)
                        .push_constant_ranges(&push),
                    None,
                )
                .map_err(|e| WarpError::new("create pipeline layout", e))?;

            for (slot, spv) in [VERTEX_SPV, FRAGMENT_SPV].into_iter().enumerate() {
                let words = ash::util::read_spv(&mut Cursor::new(spv))
                    .map_err(|e| WarpError::new("read SPIR-V", e))?;
                self.shaders[slot] = device
                    .create_shader_module(&vk::ShaderModuleCreateInfo::default().code(&words), None)
                    .map_err(|e| WarpError::new("create shader module", e))?;
            }
            let stages = [
                vk::PipelineShaderStageCreateInfo::default()
                    .stage(vk::ShaderStageFlags::VERTEX)
                    .module(self.shaders[0])
                    .name(c"main"),
                vk::PipelineShaderStageCreateInfo::default()
                    .stage(vk::ShaderStageFlags::FRAGMENT)
                    .module(self.shaders[1])
                    .name(c"main"),
            ];
            let vertex_input = vk::PipelineVertexInputStateCreateInfo::default();
            let assembly = vk::PipelineInputAssemblyStateCreateInfo::default()
                .topology(vk::PrimitiveTopology::TRIANGLE_LIST);
            let viewport = vk::PipelineViewportStateCreateInfo::default()
                .viewport_count(1)
                .scissor_count(1);
            // Folds flip triangles: never cull.
            let raster = vk::PipelineRasterizationStateCreateInfo::default()
                .polygon_mode(vk::PolygonMode::FILL)
                .cull_mode(vk::CullModeFlags::NONE)
                .front_face(vk::FrontFace::COUNTER_CLOCKWISE)
                .line_width(1.0);
            let multisample = vk::PipelineMultisampleStateCreateInfo::default()
                .rasterization_samples(vk::SampleCountFlags::TYPE_1);
            let depth_state = vk::PipelineDepthStencilStateCreateInfo::default()
                .depth_test_enable(true)
                .depth_write_enable(true)
                .depth_compare_op(vk::CompareOp::LESS);
            let blend_attachment = [vk::PipelineColorBlendAttachmentState::default()
                .color_write_mask(vk::ColorComponentFlags::RGBA)];
            let blend =
                vk::PipelineColorBlendStateCreateInfo::default().attachments(&blend_attachment);
            let dynamic_states = [vk::DynamicState::VIEWPORT, vk::DynamicState::SCISSOR];
            let dynamic =
                vk::PipelineDynamicStateCreateInfo::default().dynamic_states(&dynamic_states);
            let info = [vk::GraphicsPipelineCreateInfo::default()
                .stages(&stages)
                .vertex_input_state(&vertex_input)
                .input_assembly_state(&assembly)
                .viewport_state(&viewport)
                .rasterization_state(&raster)
                .multisample_state(&multisample)
                .depth_stencil_state(&depth_state)
                .color_blend_state(&blend)
                .dynamic_state(&dynamic)
                .layout(self.pipeline_layout)
                .render_pass(self.render_pass)
                .subpass(0)];
            self.pipeline = device
                .create_graphics_pipelines(vk::PipelineCache::null(), &info, None)
                .map_err(|(_, e)| WarpError::new("create graphics pipeline", e))?[0];

            self.sampler = device
                .create_sampler(
                    &vk::SamplerCreateInfo::default()
                        .mag_filter(filter)
                        .min_filter(filter)
                        .mipmap_mode(vk::SamplerMipmapMode::NEAREST)
                        .address_mode_u(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                        .address_mode_v(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                        .address_mode_w(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                        .max_lod(0.0),
                    None,
                )
                .map_err(|e| WarpError::new("create sampler", e))?;
        }
        Ok(())
    }

    unsafe fn create_depth(
        &mut self,
        memory: &vk::PhysicalDeviceMemoryProperties,
    ) -> Result<(), WarpError> {
        let device = &self.device;
        // SAFETY: plain object creation on a live device (see `new`).
        unsafe {
            self.depth_image = device
                .create_image(
                    &vk::ImageCreateInfo::default()
                        .image_type(vk::ImageType::TYPE_2D)
                        .format(DEPTH_FORMAT)
                        .extent(vk::Extent3D {
                            width: self.extent.width,
                            height: self.extent.height,
                            depth: 1,
                        })
                        .mip_levels(1)
                        .array_layers(1)
                        .samples(vk::SampleCountFlags::TYPE_1)
                        .tiling(vk::ImageTiling::OPTIMAL)
                        .usage(vk::ImageUsageFlags::DEPTH_STENCIL_ATTACHMENT)
                        .sharing_mode(vk::SharingMode::EXCLUSIVE)
                        .initial_layout(vk::ImageLayout::UNDEFINED),
                    None,
                )
                .map_err(|e| WarpError::new("create depth image", e))?;
            let requirements = device.get_image_memory_requirements(self.depth_image);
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
            })
            .ok_or_else(|| WarpError::new("select depth memory", "no compatible type"))?;
            self.depth_memory = device
                .allocate_memory(
                    &vk::MemoryAllocateInfo::default()
                        .allocation_size(requirements.size)
                        .memory_type_index(index),
                    None,
                )
                .map_err(|e| WarpError::new("allocate depth memory", e))?;
            device
                .bind_image_memory(self.depth_image, self.depth_memory, 0)
                .map_err(|e| WarpError::new("bind depth memory", e))?;
            self.depth_view = device
                .create_image_view(
                    &vk::ImageViewCreateInfo::default()
                        .image(self.depth_image)
                        .view_type(vk::ImageViewType::TYPE_2D)
                        .format(DEPTH_FORMAT)
                        .subresource_range(vk::ImageSubresourceRange {
                            aspect_mask: vk::ImageAspectFlags::DEPTH,
                            base_mip_level: 0,
                            level_count: 1,
                            base_array_layer: 0,
                            layer_count: 1,
                        }),
                    None,
                )
                .map_err(|e| WarpError::new("create depth view", e))?;
        }
        Ok(())
    }

    unsafe fn create_slots(
        &mut self,
        memory: &vk::PhysicalDeviceMemoryProperties,
        format: vk::Format,
        images: &[vk::Image],
    ) -> Result<(), WarpError> {
        let count = images.len() as u32;
        let device = self.device.clone();
        // SAFETY: plain object creation on a live device (see `new`); each
        // slot is pushed as soon as its first handle exists so Drop sees it.
        unsafe {
            let sizes = [
                vk::DescriptorPoolSize::default()
                    .ty(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                    .descriptor_count(count),
                vk::DescriptorPoolSize::default()
                    .ty(vk::DescriptorType::STORAGE_BUFFER)
                    .descriptor_count(count),
            ];
            self.descriptor_pool = device
                .create_descriptor_pool(
                    &vk::DescriptorPoolCreateInfo::default()
                        .max_sets(count)
                        .pool_sizes(&sizes),
                    None,
                )
                .map_err(|e| WarpError::new("create descriptor pool", e))?;
            if self.timestamp_timing.is_some() {
                self.query_pool = device
                    .create_query_pool(
                        &vk::QueryPoolCreateInfo::default()
                            .query_type(vk::QueryType::TIMESTAMP)
                            .query_count(count * 2),
                        None,
                    )
                    .map_err(|e| WarpError::new("create timestamp pool", e))?;
            }
            for &image in images {
                self.slots.push(Slot {
                    color_views: [vk::ImageView::null(); 2],
                    framebuffers: [vk::Framebuffer::null(); 2],
                    buffer: vk::Buffer::null(),
                    memory: vk::DeviceMemory::null(),
                    mapped: std::ptr::null_mut(),
                    descriptor_set: vk::DescriptorSet::null(),
                    source_id: None,
                    timing_pending: false,
                });
                let slot = self.slots.last_mut().expect("pushed above");
                for layer in 0..2 {
                    slot.color_views[layer] = device
                        .create_image_view(
                            &vk::ImageViewCreateInfo::default()
                                .image(image)
                                .view_type(vk::ImageViewType::TYPE_2D)
                                .format(format)
                                .subresource_range(COLOR_LAYER_RANGE(layer as u32)),
                            None,
                        )
                        .map_err(|e| WarpError::new("create eye view", e))?;
                    let attachments = [slot.color_views[layer], self.depth_view];
                    slot.framebuffers[layer] = device
                        .create_framebuffer(
                            &vk::FramebufferCreateInfo::default()
                                .render_pass(self.render_pass)
                                .attachments(&attachments)
                                .width(self.extent.width)
                                .height(self.extent.height)
                                .layers(1),
                            None,
                        )
                        .map_err(|e| WarpError::new("create eye framebuffer", e))?;
                }
                slot.buffer = device
                    .create_buffer(
                        &vk::BufferCreateInfo::default()
                            .size(FIELD_BYTES)
                            .usage(vk::BufferUsageFlags::STORAGE_BUFFER)
                            .sharing_mode(vk::SharingMode::EXCLUSIVE),
                        None,
                    )
                    .map_err(|e| WarpError::new("create field buffer", e))?;
                let requirements = device.get_buffer_memory_requirements(slot.buffer);
                let index = memory_type(
                    memory,
                    requirements.memory_type_bits,
                    vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT,
                )
                .ok_or_else(|| WarpError::new("select field memory", "no host-coherent type"))?;
                slot.memory = device
                    .allocate_memory(
                        &vk::MemoryAllocateInfo::default()
                            .allocation_size(requirements.size)
                            .memory_type_index(index),
                        None,
                    )
                    .map_err(|e| WarpError::new("allocate field memory", e))?;
                device
                    .bind_buffer_memory(slot.buffer, slot.memory, 0)
                    .map_err(|e| WarpError::new("bind field memory", e))?;
                slot.mapped = device
                    .map_memory(slot.memory, 0, FIELD_BYTES, vk::MemoryMapFlags::empty())
                    .map_err(|e| WarpError::new("map field memory", e))?
                    .cast();
                let layouts = [self.set_layout];
                slot.descriptor_set = device
                    .allocate_descriptor_sets(
                        &vk::DescriptorSetAllocateInfo::default()
                            .descriptor_pool(self.descriptor_pool)
                            .set_layouts(&layouts),
                    )
                    .map_err(|e| WarpError::new("allocate descriptor set", e))?[0];
                let buffer_info = [vk::DescriptorBufferInfo::default()
                    .buffer(slot.buffer)
                    .offset(0)
                    .range(FIELD_BYTES)];
                device.update_descriptor_sets(
                    &[vk::WriteDescriptorSet::default()
                        .dst_set(slot.descriptor_set)
                        .dst_binding(1)
                        .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
                        .buffer_info(&buffer_info)],
                    &[],
                );
            }
        }
        Ok(())
    }

    /// Records the warp of `source` by `ratio` source intervals into the
    /// swapchain image of `slot`, leaving it in `COLOR_ATTACHMENT_OPTIMAL`.
    /// Returns the GPU time of the previous recording of this slot, in µs.
    ///
    /// # Safety
    /// `command` is recording on the device's graphics queue; the previous
    /// submission that used `slot` has completed; `source.image` stays alive
    /// and in `TRANSFER_SRC_OPTIMAL` until this submission completes, and has
    /// `SAMPLED` usage.
    pub(crate) unsafe fn record(
        &mut self,
        command: vk::CommandBuffer,
        slot_index: usize,
        source: WarpSource,
        field: &MotionField,
        ratio: f32,
    ) -> Result<Option<u32>, WarpError> {
        let shape = field.shape();
        if shape.eyes() != 2 || shape.blocks() > MAX_FIELD_WORDS {
            return Err(WarpError::new(
                "check field",
                "needs two eyes within limits",
            ));
        }
        let extent = self.extent;
        let query_pool = self.query_pool;
        let timestamp_timing = self.timestamp_timing;
        let device = self.device.clone();
        let sampler = self.sampler;
        let slot = self
            .slots
            .get_mut(slot_index)
            .ok_or_else(|| WarpError::new("select slot", "index out of range"))?;
        // SAFETY: see the function contract; the slot's buffer, views and
        // descriptor set are no longer read by the GPU.
        unsafe {
            let previous_us = match (slot.timing_pending, timestamp_timing) {
                (true, Some((period, valid_bits))) => {
                    let mut stamps = [0_u64; 2];
                    device
                        .get_query_pool_results(
                            query_pool,
                            slot_index as u32 * 2,
                            &mut stamps,
                            vk::QueryResultFlags::TYPE_64 | vk::QueryResultFlags::WAIT,
                        )
                        .ok()
                        .map(|()| {
                            let mask = if valid_bits >= 64 {
                                u64::MAX
                            } else {
                                (1_u64 << valid_bits) - 1
                            };
                            let ticks = stamps[1].wrapping_sub(stamps[0]) & mask;
                            let ns = ticks as f64 * f64::from(period);
                            (ns / 1_000.0).round().min(f64::from(u32::MAX)) as u32
                        })
                }
                _ => None,
            };
            slot.timing_pending = false;

            // Field: one word per block, dx | dy << 8 | confidence << 16.
            let words = std::slice::from_raw_parts_mut(slot.mapped, shape.blocks());
            for ((word, vector), confidence) in words
                .iter_mut()
                .zip(field.vectors())
                .zip(field.confidence())
            {
                *word = u32::from(vector[0] as u8)
                    | u32::from(vector[1] as u8) << 8
                    | u32::from(*confidence) << 16;
            }

            if slot.source_id != Some(source.source_id) {
                let image_info = [vk::DescriptorImageInfo::default()
                    .sampler(sampler)
                    .image_view(source.image_view)
                    .image_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)];
                device.update_descriptor_sets(
                    &[vk::WriteDescriptorSet::default()
                        .dst_set(slot.descriptor_set)
                        .dst_binding(0)
                        .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                        .image_info(&image_info)],
                    &[],
                );
                slot.source_id = Some(source.source_id);
            }

            let to_read = vk::ImageMemoryBarrier::default()
                .src_access_mask(vk::AccessFlags::MEMORY_WRITE)
                .dst_access_mask(vk::AccessFlags::SHADER_READ)
                .old_layout(vk::ImageLayout::TRANSFER_SRC_OPTIMAL)
                .new_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)
                .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .image(source.image)
                .subresource_range(COLOR_LAYER_RANGE(0));
            device.cmd_pipeline_barrier(
                command,
                vk::PipelineStageFlags::ALL_COMMANDS,
                vk::PipelineStageFlags::FRAGMENT_SHADER,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                &[to_read],
            );
            if timestamp_timing.is_some() {
                device.cmd_reset_query_pool(command, query_pool, slot_index as u32 * 2, 2);
                device.cmd_write_timestamp(
                    command,
                    vk::PipelineStageFlags::TOP_OF_PIPE,
                    query_pool,
                    slot_index as u32 * 2,
                );
            }

            let clear = [
                vk::ClearValue::default(),
                vk::ClearValue {
                    depth_stencil: vk::ClearDepthStencilValue {
                        depth: 1.0,
                        stencil: 0,
                    },
                },
            ];
            let area = vk::Rect2D {
                offset: vk::Offset2D { x: 0, y: 0 },
                extent,
            };
            let quads = u32::from(shape.grid_w()) * u32::from(shape.grid_h());
            let width = source.extent.width as f32;
            let height = source.extent.height as f32;
            for eye in 0..2 {
                let (x0, x1) = source.eye_x[eye];
                let eye_w = (x1 - x0).max(1) as f32;
                let push = push_constants(
                    [x0 as f32 / width, 0.0, eye_w / width, 1.0],
                    [eye_w, height],
                    ratio,
                    1.0 / f32::from(shape.quant()),
                    [
                        u32::from(shape.grid_w()),
                        u32::from(shape.grid_h()),
                        u32::from(shape.block_px()),
                        eye as u32 * quads,
                    ],
                );
                device.cmd_begin_render_pass(
                    command,
                    &vk::RenderPassBeginInfo::default()
                        .render_pass(self.render_pass)
                        .framebuffer(slot.framebuffers[eye])
                        .render_area(area)
                        .clear_values(&clear),
                    vk::SubpassContents::INLINE,
                );
                device.cmd_bind_pipeline(command, vk::PipelineBindPoint::GRAPHICS, self.pipeline);
                device.cmd_bind_descriptor_sets(
                    command,
                    vk::PipelineBindPoint::GRAPHICS,
                    self.pipeline_layout,
                    0,
                    &[slot.descriptor_set],
                    &[],
                );
                device.cmd_set_viewport(
                    command,
                    0,
                    &[vk::Viewport {
                        x: 0.0,
                        y: 0.0,
                        width: extent.width as f32,
                        height: extent.height as f32,
                        min_depth: 0.0,
                        max_depth: 1.0,
                    }],
                );
                device.cmd_set_scissor(command, 0, &[area]);
                device.cmd_push_constants(
                    command,
                    self.pipeline_layout,
                    vk::ShaderStageFlags::VERTEX,
                    0,
                    &push,
                );
                // The mesh, then one full-eye quad behind it.
                device.cmd_draw(command, quads * 6 + 6, 1, 0, 0);
                device.cmd_end_render_pass(command);
            }

            if timestamp_timing.is_some() {
                device.cmd_write_timestamp(
                    command,
                    vk::PipelineStageFlags::BOTTOM_OF_PIPE,
                    query_pool,
                    slot_index as u32 * 2 + 1,
                );
                slot.timing_pending = true;
            }
            let back = vk::ImageMemoryBarrier::default()
                .src_access_mask(vk::AccessFlags::SHADER_READ)
                .dst_access_mask(vk::AccessFlags::TRANSFER_READ)
                .old_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)
                .new_layout(vk::ImageLayout::TRANSFER_SRC_OPTIMAL)
                .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .image(source.image)
                .subresource_range(COLOR_LAYER_RANGE(0));
            device.cmd_pipeline_barrier(
                command,
                vk::PipelineStageFlags::FRAGMENT_SHADER,
                vk::PipelineStageFlags::ALL_COMMANDS,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                &[back],
            );
            Ok(previous_us)
        }
    }
}

fn push_constants(
    src_rect: [f32; 4],
    eye_px: [f32; 2],
    ratio: f32,
    inv_quant: f32,
    ints: [u32; 4],
) -> [u8; PUSH_BYTES] {
    let mut bytes = [0_u8; PUSH_BYTES];
    let floats = src_rect.into_iter().chain(eye_px).chain([ratio, inv_quant]);
    for (i, value) in floats.enumerate() {
        bytes[i * 4..i * 4 + 4].copy_from_slice(&value.to_le_bytes());
    }
    for (i, value) in ints.into_iter().enumerate() {
        bytes[32 + i * 4..36 + i * 4].copy_from_slice(&value.to_le_bytes());
    }
    bytes
}

impl Drop for SswWarpProgram {
    fn drop(&mut self) {
        let device = &self.device;
        // SAFETY: the owner waits for the device to be idle (or for every
        // submission that used this program) before dropping it. Null
        // handles are ignored by Vulkan destroy calls.
        unsafe {
            for slot in self.slots.drain(..) {
                for framebuffer in slot.framebuffers {
                    device.destroy_framebuffer(framebuffer, None);
                }
                for view in slot.color_views {
                    device.destroy_image_view(view, None);
                }
                device.destroy_buffer(slot.buffer, None);
                if slot.memory != vk::DeviceMemory::null() {
                    device.free_memory(slot.memory, None);
                }
            }
            device.destroy_query_pool(self.query_pool, None);
            device.destroy_descriptor_pool(self.descriptor_pool, None);
            device.destroy_image_view(self.depth_view, None);
            device.destroy_image(self.depth_image, None);
            if self.depth_memory != vk::DeviceMemory::null() {
                device.free_memory(self.depth_memory, None);
            }
            device.destroy_sampler(self.sampler, None);
            device.destroy_pipeline(self.pipeline, None);
            for shader in self.shaders {
                device.destroy_shader_module(shader, None);
            }
            device.destroy_pipeline_layout(self.pipeline_layout, None);
            device.destroy_descriptor_set_layout(self.set_layout, None);
            device.destroy_render_pass(self.render_pass, None);
        }
    }
}

#[cfg(test)]
mod gpu_tests {
    //! Runs the warp on the PC's GPU and compares it with
    //! `snail_ssw::mesh_warp`. Skipped (with a note) without a Vulkan device.

    use super::*;
    use snail_ssw::testscene::textured;
    use snail_ssw::{mean_abs_diff, mesh_warp, FieldShape, Plane};

    const FORMAT: vk::Format = vk::Format::R8G8B8A8_UNORM;

    struct Host {
        _entry: ash::Entry,
        instance: ash::Instance,
        device: ash::Device,
        queue: vk::Queue,
        family: u32,
        memory: vk::PhysicalDeviceMemoryProperties,
        timestamp_timing: Option<(f32, u32)>,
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
                            .position(|f| f.queue_flags.contains(vk::QueueFlags::GRAPHICS))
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
                Some(Self {
                    queue: device.get_device_queue(family, 0),
                    memory: instance.get_physical_device_memory_properties(physical),
                    timestamp_timing: (valid_bits > 0)
                        .then_some((properties.limits.timestamp_period, valid_bits)),
                    name: properties
                        .device_name_as_c_str()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_default(),
                    _entry: entry,
                    instance,
                    device,
                    family,
                })
            }
        }

        unsafe fn image(
            &self,
            width: u32,
            height: u32,
            layers: u32,
            usage: vk::ImageUsageFlags,
        ) -> (vk::Image, vk::DeviceMemory) {
            // SAFETY: plain creation on the live test device.
            unsafe {
                let image = self
                    .device
                    .create_image(
                        &vk::ImageCreateInfo::default()
                            .image_type(vk::ImageType::TYPE_2D)
                            .format(FORMAT)
                            .extent(vk::Extent3D {
                                width,
                                height,
                                depth: 1,
                            })
                            .mip_levels(1)
                            .array_layers(layers)
                            .samples(vk::SampleCountFlags::TYPE_1)
                            .tiling(vk::ImageTiling::OPTIMAL)
                            .usage(usage)
                            .initial_layout(vk::ImageLayout::UNDEFINED),
                        None,
                    )
                    .unwrap();
                let req = self.device.get_image_memory_requirements(image);
                let index = memory_type(
                    &self.memory,
                    req.memory_type_bits,
                    vk::MemoryPropertyFlags::DEVICE_LOCAL,
                )
                .unwrap();
                let memory = self
                    .device
                    .allocate_memory(
                        &vk::MemoryAllocateInfo::default()
                            .allocation_size(req.size)
                            .memory_type_index(index),
                        None,
                    )
                    .unwrap();
                self.device.bind_image_memory(image, memory, 0).unwrap();
                (image, memory)
            }
        }

        unsafe fn buffer(&self, bytes: u64) -> (vk::Buffer, vk::DeviceMemory, *mut u8) {
            // SAFETY: plain creation on the live test device.
            unsafe {
                let buffer = self
                    .device
                    .create_buffer(
                        &vk::BufferCreateInfo::default().size(bytes).usage(
                            vk::BufferUsageFlags::TRANSFER_SRC | vk::BufferUsageFlags::TRANSFER_DST,
                        ),
                        None,
                    )
                    .unwrap();
                let req = self.device.get_buffer_memory_requirements(buffer);
                let index = memory_type(
                    &self.memory,
                    req.memory_type_bits,
                    vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT,
                )
                .unwrap();
                let memory = self
                    .device
                    .allocate_memory(
                        &vk::MemoryAllocateInfo::default()
                            .allocation_size(req.size)
                            .memory_type_index(index),
                        None,
                    )
                    .unwrap();
                self.device.bind_buffer_memory(buffer, memory, 0).unwrap();
                let mapped = self
                    .device
                    .map_memory(memory, 0, bytes, vk::MemoryMapFlags::empty())
                    .unwrap()
                    .cast();
                (buffer, memory, mapped)
            }
        }

        /// Warps the side-by-side `eyes` (grey) into a swapchain of `dst_extent`
        /// and reads both layers back.
        fn warp_to(
            &self,
            eyes: [&Plane; 2],
            dst_extent: (u32, u32),
            field: &MotionField,
            ratio: f32,
        ) -> ([Plane; 2], Option<u32>) {
            let (w, h) = (
                eyes[0].view().width() as u32,
                eyes[0].view().height() as u32,
            );
            let (dw, dh) = dst_extent;
            let device = &self.device;
            let layer = |l| vk::ImageSubresourceLayers {
                aspect_mask: vk::ImageAspectFlags::COLOR,
                mip_level: 0,
                base_array_layer: l,
                layer_count: 1,
            };
            let barrier = |image, old, new, src, dst, layers| {
                vk::ImageMemoryBarrier::default()
                    .src_access_mask(src)
                    .dst_access_mask(dst)
                    .old_layout(old)
                    .new_layout(new)
                    .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                    .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                    .image(image)
                    .subresource_range(vk::ImageSubresourceRange {
                        aspect_mask: vk::ImageAspectFlags::COLOR,
                        base_mip_level: 0,
                        level_count: 1,
                        base_array_layer: 0,
                        layer_count: layers,
                    })
            };
            // SAFETY: test-only objects on the live device; the queue is idle
            // before anything is read back or destroyed.
            unsafe {
                let (source, source_memory) = self.image(
                    2 * w,
                    h,
                    1,
                    vk::ImageUsageFlags::SAMPLED
                        | vk::ImageUsageFlags::TRANSFER_DST
                        | vk::ImageUsageFlags::TRANSFER_SRC,
                );
                let source_view = device
                    .create_image_view(
                        &vk::ImageViewCreateInfo::default()
                            .image(source)
                            .view_type(vk::ImageViewType::TYPE_2D)
                            .format(FORMAT)
                            .subresource_range(COLOR_LAYER_RANGE(0)),
                        None,
                    )
                    .unwrap();
                let (target, target_memory) = self.image(
                    dw,
                    dh,
                    2,
                    vk::ImageUsageFlags::COLOR_ATTACHMENT | vk::ImageUsageFlags::TRANSFER_SRC,
                );
                let src_bytes = u64::from(2 * w * h * 4);
                let dst_bytes = u64::from(2 * dw * dh * 4);
                let (staging, staging_memory, mapped) = self.buffer(src_bytes.max(dst_bytes));
                let pixels = std::slice::from_raw_parts_mut(mapped, src_bytes.max(dst_bytes) as usize);
                for y in 0..h as usize {
                    for x in 0..2 * w as usize {
                        let eye = x / w as usize;
                        let v = eyes[eye].view().at(x % w as usize, y);
                        let i = (y * 2 * w as usize + x) * 4;
                        pixels[i..i + 4].copy_from_slice(&[v, v, v, 255]);
                    }
                }
                let mut program = SswWarpProgram::new(
                    device,
                    &self.memory,
                    FORMAT,
                    vk::Extent2D {
                        width: dw,
                        height: dh,
                    },
                    &[target],
                    vk::Filter::LINEAR,
                    self.timestamp_timing,
                )
                .unwrap();
                let pool = device
                    .create_command_pool(
                        &vk::CommandPoolCreateInfo::default().queue_family_index(self.family),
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
                let mut gpu_us = None;
                for pass in 0..2 {
                    device
                        .reset_command_pool(pool, vk::CommandPoolResetFlags::empty())
                        .unwrap();
                    device
                        .begin_command_buffer(command, &vk::CommandBufferBeginInfo::default())
                        .unwrap();
                    device.cmd_pipeline_barrier(
                        command,
                        vk::PipelineStageFlags::ALL_COMMANDS,
                        vk::PipelineStageFlags::TRANSFER,
                        vk::DependencyFlags::empty(),
                        &[],
                        &[],
                        &[barrier(
                            source,
                            vk::ImageLayout::UNDEFINED,
                            vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                            vk::AccessFlags::empty(),
                            vk::AccessFlags::TRANSFER_WRITE,
                            1,
                        )],
                    );
                    device.cmd_copy_buffer_to_image(
                        command,
                        staging,
                        source,
                        vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                        &[vk::BufferImageCopy::default()
                            .image_subresource(layer(0))
                            .image_extent(vk::Extent3D {
                                width: 2 * w,
                                height: h,
                                depth: 1,
                            })],
                    );
                    device.cmd_pipeline_barrier(
                        command,
                        vk::PipelineStageFlags::TRANSFER,
                        vk::PipelineStageFlags::ALL_COMMANDS,
                        vk::DependencyFlags::empty(),
                        &[],
                        &[],
                        &[barrier(
                            source,
                            vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                            vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                            vk::AccessFlags::TRANSFER_WRITE,
                            vk::AccessFlags::TRANSFER_READ,
                            1,
                        )],
                    );
                    let previous = program
                        .record(
                            command,
                            0,
                            WarpSource {
                                source_id: 1,
                                image: source,
                                image_view: source_view,
                                extent: vk::Extent2D {
                                    width: 2 * w,
                                    height: h,
                                },
                                eye_x: [(0, w as i32), (w as i32, 2 * w as i32)],
                            },
                            field,
                            ratio,
                        )
                        .unwrap();
                    if pass == 1 {
                        gpu_us = previous;
                    }
                    device.cmd_pipeline_barrier(
                        command,
                        vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT,
                        vk::PipelineStageFlags::TRANSFER,
                        vk::DependencyFlags::empty(),
                        &[],
                        &[],
                        &[barrier(
                            target,
                            vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL,
                            vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                            vk::AccessFlags::COLOR_ATTACHMENT_WRITE,
                            vk::AccessFlags::TRANSFER_READ,
                            2,
                        )],
                    );
                    let half = u64::from(dw * dh * 4);
                    let copies = [0, 1].map(|l| {
                        vk::BufferImageCopy::default()
                            .buffer_offset(half * u64::from(l))
                            .image_subresource(layer(l))
                            .image_extent(vk::Extent3D {
                                width: dw,
                                height: dh,
                                depth: 1,
                            })
                    });
                    device.cmd_copy_image_to_buffer(
                        command,
                        target,
                        vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                        staging,
                        &copies,
                    );
                    device.end_command_buffer(command).unwrap();
                    let commands = [command];
                    device
                        .queue_submit(
                            self.queue,
                            &[vk::SubmitInfo::default().command_buffers(&commands)],
                            vk::Fence::null(),
                        )
                        .unwrap();
                    device.queue_wait_idle(self.queue).unwrap();
                    if pass == 0 {
                        // Restore the source pixels the readback overwrote.
                        for y in 0..h as usize {
                            for x in 0..2 * w as usize {
                                let eye = x / w as usize;
                                let v = eyes[eye].view().at(x % w as usize, y);
                                let i = (y * 2 * w as usize + x) * 4;
                                pixels[i..i + 4].copy_from_slice(&[v, v, v, 255]);
                            }
                        }
                    }
                }
                let out = [0, 1].map(|l| {
                    let base = l * (dw * dh * 4) as usize;
                    Plane::from_fn(dw as usize, dh as usize, |x, y| {
                        pixels[base + (y * dw as usize + x) * 4]
                    })
                    .unwrap()
                });
                drop(program);
                device.destroy_command_pool(pool, None);
                device.destroy_buffer(staging, None);
                device.free_memory(staging_memory, None);
                device.destroy_image(target, None);
                device.free_memory(target_memory, None);
                device.destroy_image_view(source_view, None);
                device.destroy_image(source, None);
                device.free_memory(source_memory, None);
                (out, gpu_us)
            }
        }

        /// Warps the side-by-side `eyes` (grey) at 1:1 extent and reads both layers back.
        fn warp(
            &self,
            eyes: [&Plane; 2],
            field: &MotionField,
            ratio: f32,
        ) -> ([Plane; 2], Option<u32>) {
            let (w, h) = (
                eyes[0].view().width() as u32,
                eyes[0].view().height() as u32,
            );
            self.warp_to(eyes, (w, h), field, ratio)
        }
    }

    impl Drop for Host {
        fn drop(&mut self) {
            // SAFETY: every child object was destroyed in `warp`.
            unsafe {
                let _ = self.device.device_wait_idle();
                self.device.destroy_device(None);
                self.instance.destroy_instance(None);
            }
        }
    }

    /// A field with two objects moving in opposite directions per eye, a
    /// zero border ring and some unconfident blocks.
    fn scene_field(shape: FieldShape) -> MotionField {
        let mut field = MotionField::zeroed(shape);
        let (gw, gh) = (usize::from(shape.grid_w()), usize::from(shape.grid_h()));
        for eye in 0..2 {
            for by in 1..gh - 1 {
                for bx in 1..gw - 1 {
                    let (v, c) = if (3..8).contains(&bx) && (2..6).contains(&by) {
                        ([20, -6], 3)
                    } else if (9..13).contains(&bx) && (4..9).contains(&by) {
                        ([-14, 10], 2)
                    } else if (bx + by + eye) % 7 == 0 {
                        ([60, 60], 0)
                    } else {
                        ([2, 1], 3)
                    };
                    let v = if eye == 1 { [v[0] / 2, v[1]] } else { v };
                    field.set(eye, bx, by, v, c);
                }
            }
        }
        field
    }

    #[test]
    fn gpu_warp_matches_the_cpu_reference() {
        let Some(host) = Host::new() else {
            eprintln!("no Vulkan device: SSW warp GPU test skipped");
            return;
        };
        let (w, h) = (256, 176);
        let eyes = [
            textured(w, h, [0.0, 0.0], 11),
            textured(w, h, [3.0, 0.0], 12),
        ];
        let shape = FieldShape::covering(2, w, h, 16, 2).unwrap();
        let field = scene_field(shape);
        for ratio in [0.5_f32, 1.0] {
            let (gpu, timing) = host.warp([&eyes[0], &eyes[1]], &field, ratio);
            for eye in 0..2 {
                let cpu = mesh_warp(eyes[eye].view(), &field, eye, 1.0, ratio);
                let mad = mean_abs_diff(gpu[eye].view(), cpu.view());
                let off = (0..h)
                    .flat_map(|y| (0..w).map(move |x| (x, y)))
                    .filter(|&(x, y)| gpu[eye].view().at(x, y).abs_diff(cpu.view().at(x, y)) > 8)
                    .count();
                eprintln!(
                    "{}: ratio {ratio} eye {eye}: mean |GPU−CPU| = {mad:.3}, {off} px > 8 levels, gpu {:?} µs",
                    host.name, timing
                );
                assert!(mad < 0.6, "mean abs diff {mad}");
                // Edge pixels of folds may resolve differently (rasterization
                // rules differ from the CPU's); keep them rare.
                assert!(off * 1000 < w * h, "{off} pixels differ");
            }
            // The objects really moved: the warp is not the identity.
            assert!(mean_abs_diff(gpu[0].view(), eyes[0].view()) > 1.0);
        }
    }

    #[test]
    fn zero_ratio_is_the_identity_on_the_gpu() {
        let Some(host) = Host::new() else {
            eprintln!("no Vulkan device: SSW warp GPU test skipped");
            return;
        };
        let (w, h) = (128, 96);
        let eyes = [textured(w, h, [0.0, 0.0], 3), textured(w, h, [1.0, 2.0], 4)];
        let shape = FieldShape::covering(2, w, h, 16, 2).unwrap();
        let (gpu, _) = host.warp([&eyes[0], &eyes[1]], &scene_field(shape), 0.0);
        for eye in 0..2 {
            assert_eq!(gpu[eye], eyes[eye], "eye {eye}");
        }
    }

    #[test]
    fn upscaled_sbs_warp_does_not_bleed_across_eye_seam() {
        let Some(host) = Host::new() else {
            eprintln!("no Vulkan device: SSW warp GPU test skipped");
            return;
        };
        let (w, h) = (128, 96);
        let (dw, dh) = (160, 120);
        let left = Plane::from_fn(w, h, |_, _| 20).unwrap();
        let right = Plane::from_fn(w, h, |_, _| 240).unwrap();
        let shape = FieldShape::covering(2, w, h, 16, 2).unwrap();
        let (gpu, _) =
            host.warp_to([&left, &right], (dw as u32, dh as u32), &scene_field(shape), 0.5);
        for y in 0..dh {
            assert_eq!(gpu[0].view().at(dw - 1, y), 20, "left eye bled at y={y}");
            assert_eq!(gpu[1].view().at(0, y), 240, "right eye bled at y={y}");
        }
    }
}
