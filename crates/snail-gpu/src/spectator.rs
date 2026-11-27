//! Streamers spectator view (RFC-0010, plan STR-2).
//!
//! [`SpectatorRenderer`] reprojects one undistorted game eye, by rotation
//! only, to a smoothed camera orientation and writes it as sRGB RGBA8 into a
//! small ring of linear, exportable canvases. The clip encoder samples a
//! canvas like a desktop buffer and the OBS mirror receives the same canvases
//! as DMA-BUFs.
//!
//! The renderer keeps its own import of the game's eye images (the frame host
//! hands it a duplicate of each registration fd) and runs right after the
//! main composition has finished on the same queue, so it reads the eye the
//! game has already finished rendering and needs no acquire semaphore.

use std::os::fd::OwnedFd;
use std::time::Duration;

use ash::vk;
use snail_local_ipc::{ImageTable, RegisterImageMsg, SubmitEyeMsg};

use crate::device::GpuError;
use crate::dmabuf::{import_dmabuf_image, ExportedDmaBufRgba, ExternalDmaBufPlaneDesc};
use crate::{GpuDevice, ImportedDmaBufImage};

const SPECTATOR_RGBA_SPV: &[u8] = include_bytes!("../assets/spectator_rgba.spv");

/// Canvases in the ring: one being written, up to two with the clip encoder
/// (one encoding, one queued) and one held by OBS.
pub const SPECTATOR_CANVAS_SLOTS: usize = 4;

/// Output field of view relative to the eye's, so that the margin absorbs the
/// difference between the smoothed camera and the head.
pub const SPECTATOR_FOV_ZOOM: f32 = 0.85;

/// Push constants of `spectator_rgba.comp` (std430 layout, 120 bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct SpectatorPushConstants {
    bounds: [f32; 4],
    src_fov: [f32; 4],
    out_fov: [f32; 4],
    rot0: [f32; 4],
    rot1: [f32; 4],
    rot2: [f32; 4],
    out_size: [u32; 2],
    src_size: [u32; 2],
    linear_src: u32,
    taps: u32,
}

/// How one spectator frame looks at the eye.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SpectatorView {
    /// Tangents `[left, right, up, down]` the game rendered the eye with.
    pub src_fov_tan: [f32; 4],
    /// Tangents `[left, right, up, down]` of the spectator camera.
    pub out_fov_tan: [f32; 4],
    /// Rotation taking camera-space rays to eye-space rays (rows).
    pub camera_to_eye: [[f32; 3]; 3],
}

impl SpectatorView {
    /// Camera looking exactly where the eye looks, with `out_fov_tan`.
    pub fn aligned(src_fov_tan: [f32; 4], out_fov_tan: [f32; 4]) -> Self {
        Self {
            src_fov_tan,
            out_fov_tan,
            camera_to_eye: IDENTITY,
        }
    }
}

const IDENTITY: [[f32; 3]; 3] = [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]];

/// Rotation matrix (rows) of a unit quaternion `[x, y, z, w]`.
pub fn quat_to_matrix(q: [f32; 4]) -> [[f32; 3]; 3] {
    let n = (q[0] * q[0] + q[1] * q[1] + q[2] * q[2] + q[3] * q[3]).sqrt();
    if !n.is_finite() || n < 1.0e-6 {
        return IDENTITY;
    }
    let [x, y, z, w] = [q[0] / n, q[1] / n, q[2] / n, q[3] / n];
    [
        [
            1.0 - 2.0 * (y * y + z * z),
            2.0 * (x * y - z * w),
            2.0 * (x * z + y * w),
        ],
        [
            2.0 * (x * y + z * w),
            1.0 - 2.0 * (x * x + z * z),
            2.0 * (y * z - x * w),
        ],
        [
            2.0 * (x * z - y * w),
            2.0 * (y * z + x * w),
            1.0 - 2.0 * (x * x + y * y),
        ],
    ]
}

/// `Rᵀ_render · R_camera`: takes a ray in camera space to the space of the eye
/// rendered with head orientation `render_quat` (both world-from-local).
pub fn camera_to_eye(render_quat: [f32; 4], camera_quat: [f32; 4]) -> [[f32; 3]; 3] {
    let r = quat_to_matrix(render_quat);
    let c = quat_to_matrix(camera_quat);
    let mut out = [[0.0_f32; 3]; 3];
    for (i, row) in out.iter_mut().enumerate() {
        for (j, value) in row.iter_mut().enumerate() {
            // (Rᵀ · C)[i][j] = Σ_k R[k][i] · C[k][j]
            *value = (0..3).map(|k| r[k][i] * c[k][j]).sum();
        }
    }
    out
}

/// Spectator tangents `[left, right, up, down]` for an output of
/// `width`×`height`, centred on the view axis and fitting inside `src_fov_tan`
/// scaled by `zoom`.
pub fn spectator_fov(src_fov_tan: [f32; 4], width: u32, height: u32, zoom: f32) -> [f32; 4] {
    let [l, r, u, d] = src_fov_tan;
    let zoom = if zoom.is_finite() {
        zoom.clamp(0.1, 1.0)
    } else {
        SPECTATOR_FOV_ZOOM
    };
    let safe = |v: f32| if v.is_finite() { v } else { 1.0 };
    let max_half_w = safe((-l).min(r)).clamp(0.05, 100.0) * zoom;
    let max_half_h = safe(u.min(-d)).clamp(0.05, 100.0) * zoom;
    let aspect = width.max(1) as f32 / height.max(1) as f32;
    let (half_w, half_h) = if max_half_w / aspect <= max_half_h {
        (max_half_w, max_half_w / aspect)
    } else {
        (max_half_h * aspect, max_half_h)
    };
    [-half_w, half_w, half_h, -half_h]
}

/// GPU pass and canvas ring of the spectator view.
pub struct SpectatorRenderer {
    gpu: GpuDevice,
    eyes: ImageTable<ImportedDmaBufImage>,
    canvases: Vec<ExportedDmaBufRgba>,
    canvas_views: Vec<vk::ImageView>,
    canvas_released: [bool; SPECTATOR_CANVAS_SLOTS],
    sampler: vk::Sampler,
    descriptor_layout: vk::DescriptorSetLayout,
    descriptor_pool: vk::DescriptorPool,
    descriptor_set: vk::DescriptorSet,
    pipeline_layout: vk::PipelineLayout,
    pipeline: vk::Pipeline,
    cmd_pool: vk::CommandPool,
    cmd: vk::CommandBuffer,
    fence: vk::Fence,
    timestamp_pool: Option<vk::QueryPool>,
    last_gpu_ns: Option<u64>,
    /// Host-cached buffer the canvas is copied into for shared-memory
    /// readers (OBS without DMA-BUF), created on first use.
    readback: Option<(vk::Buffer, vk::DeviceMemory, u64)>,
}

impl SpectatorRenderer {
    /// Creates the pass with [`SPECTATOR_CANVAS_SLOTS`] canvases of
    /// `width`×`height` (even sides).
    pub fn new(gpu: &GpuDevice, width: u32, height: u32) -> Result<Self, GpuError> {
        if !valid_canvas_size(width, height) {
            return Err(GpuError::Invalid("spectator size must be even and >= 16"));
        }
        let dev = &gpu.0.device;
        let mut renderer = Self {
            gpu: gpu.clone(),
            eyes: ImageTable::new(),
            canvases: Vec::new(),
            canvas_views: Vec::new(),
            canvas_released: [false; SPECTATOR_CANVAS_SLOTS],
            sampler: vk::Sampler::null(),
            descriptor_layout: vk::DescriptorSetLayout::null(),
            descriptor_pool: vk::DescriptorPool::null(),
            descriptor_set: vk::DescriptorSet::null(),
            pipeline_layout: vk::PipelineLayout::null(),
            pipeline: vk::Pipeline::null(),
            cmd_pool: vk::CommandPool::null(),
            cmd: vk::CommandBuffer::null(),
            fence: vk::Fence::null(),
            timestamp_pool: None,
            last_gpu_ns: None,
            readback: None,
        };
        // Every handle created below is owned by `renderer` and destroyed by
        // its `Drop` (null handles are ignored), so an early `?` leaks nothing.
        let sampler_info = vk::SamplerCreateInfo::default()
            .mag_filter(vk::Filter::LINEAR)
            .min_filter(vk::Filter::LINEAR)
            .address_mode_u(vk::SamplerAddressMode::CLAMP_TO_EDGE)
            .address_mode_v(vk::SamplerAddressMode::CLAMP_TO_EDGE)
            .address_mode_w(vk::SamplerAddressMode::CLAMP_TO_EDGE);
        // SAFETY: constant sampler description.
        renderer.sampler = unsafe { dev.create_sampler(&sampler_info, None) }?;

        let bindings = [
            vk::DescriptorSetLayoutBinding::default()
                .binding(0)
                .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                .descriptor_count(1)
                .stage_flags(vk::ShaderStageFlags::COMPUTE),
            vk::DescriptorSetLayoutBinding::default()
                .binding(1)
                .descriptor_type(vk::DescriptorType::STORAGE_IMAGE)
                .descriptor_count(1)
                .stage_flags(vk::ShaderStageFlags::COMPUTE),
        ];
        // SAFETY: bindings live across the call.
        renderer.descriptor_layout = unsafe {
            dev.create_descriptor_set_layout(
                &vk::DescriptorSetLayoutCreateInfo::default().bindings(&bindings),
                None,
            )
        }?;
        let pool_sizes = [
            vk::DescriptorPoolSize::default()
                .ty(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                .descriptor_count(1),
            vk::DescriptorPoolSize::default()
                .ty(vk::DescriptorType::STORAGE_IMAGE)
                .descriptor_count(1),
        ];
        // SAFETY: pool sizes live across the call.
        renderer.descriptor_pool = unsafe {
            dev.create_descriptor_pool(
                &vk::DescriptorPoolCreateInfo::default()
                    .max_sets(1)
                    .pool_sizes(&pool_sizes),
                None,
            )
        }?;
        let set_layouts = [renderer.descriptor_layout];
        // SAFETY: pool and layout are live.
        renderer.descriptor_set = unsafe {
            dev.allocate_descriptor_sets(
                &vk::DescriptorSetAllocateInfo::default()
                    .descriptor_pool(renderer.descriptor_pool)
                    .set_layouts(&set_layouts),
            )
        }?[0];
        let push_range = [vk::PushConstantRange::default()
            .stage_flags(vk::ShaderStageFlags::COMPUTE)
            .offset(0)
            .size(std::mem::size_of::<SpectatorPushConstants>() as u32)];
        // SAFETY: layouts and ranges live across the call.
        renderer.pipeline_layout = unsafe {
            dev.create_pipeline_layout(
                &vk::PipelineLayoutCreateInfo::default()
                    .set_layouts(&set_layouts)
                    .push_constant_ranges(&push_range),
                None,
            )
        }?;
        let words: Vec<u32> = SPECTATOR_RGBA_SPV
            .as_chunks::<4>()
            .0
            .iter()
            .map(|c| u32::from_le_bytes(*c))
            .collect();
        // SAFETY: embedded SPIR-V compiled by glslc.
        let shader = unsafe {
            dev.create_shader_module(&vk::ShaderModuleCreateInfo::default().code(&words), None)
        }?;
        let stage = vk::PipelineShaderStageCreateInfo::default()
            .stage(vk::ShaderStageFlags::COMPUTE)
            .module(shader)
            .name(c"main");
        let cp_info = vk::ComputePipelineCreateInfo::default()
            .stage(stage)
            .layout(renderer.pipeline_layout);
        // SAFETY: shader and layout are live during creation.
        let pipeline =
            unsafe { dev.create_compute_pipelines(vk::PipelineCache::null(), &[cp_info], None) };
        // SAFETY: the module is not needed after pipeline creation.
        unsafe { dev.destroy_shader_module(shader, None) };
        renderer.pipeline = pipeline.map_err(|(_, e)| GpuError::Vulkan(e))?[0];

        // SAFETY: resettable pool on the device's queue family.
        renderer.cmd_pool = unsafe {
            dev.create_command_pool(
                &vk::CommandPoolCreateInfo::default()
                    .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER)
                    .queue_family_index(gpu.0.queue_family),
                None,
            )
        }?;
        // SAFETY: pool is live.
        renderer.cmd = unsafe {
            dev.allocate_command_buffers(
                &vk::CommandBufferAllocateInfo::default()
                    .command_pool(renderer.cmd_pool)
                    .level(vk::CommandBufferLevel::PRIMARY)
                    .command_buffer_count(1),
            )
        }?[0];
        // SAFETY: unsignaled fence.
        renderer.fence = unsafe { dev.create_fence(&vk::FenceCreateInfo::default(), None) }?;
        if gpu.0.timestamp_valid_bits > 0 && gpu.0.timestamp_period > 0.0 {
            let qp_info = vk::QueryPoolCreateInfo::default()
                .query_type(vk::QueryType::TIMESTAMP)
                .query_count(2);
            // SAFETY: optional; a driver refusal only disables GPU timing.
            renderer.timestamp_pool = unsafe { dev.create_query_pool(&qp_info, None) }.ok();
        }
        renderer.create_canvases(width, height)?;
        Ok(renderer)
    }

    fn create_canvases(&mut self, width: u32, height: u32) -> Result<(), GpuError> {
        let mut new_canvases = Vec::with_capacity(SPECTATOR_CANVAS_SLOTS);
        let mut new_views = Vec::with_capacity(SPECTATOR_CANVAS_SLOTS);
        for _ in 0..SPECTATOR_CANVAS_SLOTS {
            let canvas = match ExportedDmaBufRgba::create_storage_canvas(&self.gpu, width, height) {
                Ok(canvas) => canvas,
                Err(err) => {
                    for view in new_views {
                        // SAFETY: local views were never submitted.
                        unsafe { self.gpu.0.device.destroy_image_view(view, None) };
                    }
                    return Err(err);
                }
            };
            let view_info = vk::ImageViewCreateInfo::default()
                .image(canvas.image)
                .view_type(vk::ImageViewType::TYPE_2D)
                .format(vk::Format::R8G8B8A8_UNORM)
                .subresource_range(color_range());
            // SAFETY: canvas image is live with a compatible format.
            let view = match unsafe { self.gpu.0.device.create_image_view(&view_info, None) } {
                Ok(view) => view,
                Err(err) => {
                    for view in new_views {
                        // SAFETY: local views were never submitted.
                        unsafe { self.gpu.0.device.destroy_image_view(view, None) };
                    }
                    return Err(err.into());
                }
            };
            new_canvases.push(canvas);
            new_views.push(view);
        }
        self.destroy_canvases();
        self.destroy_readback();
        self.canvases = new_canvases;
        self.canvas_views = new_views;
        self.canvas_released = [false; SPECTATOR_CANVAS_SLOTS];
        Ok(())
    }

    fn destroy_readback(&mut self) {
        if let Some((buffer, memory, _)) = self.readback.take() {
            let _ = self.gpu.quiesce_lifecycle();
            // SAFETY: the device is idle and the buffer is no longer referenced.
            unsafe {
                self.gpu.0.device.destroy_buffer(buffer, None);
                self.gpu.0.device.free_memory(memory, None);
            }
        }
    }

    /// The host-cached readback buffer for the current canvas size.
    fn ensure_readback(&mut self) -> Result<(vk::Buffer, vk::DeviceMemory, u64), GpuError> {
        let (width, height) = self.size();
        let bytes = u64::from(width) * u64::from(height) * 4;
        if bytes == 0 {
            return Err(GpuError::Invalid("spectator canvases are not allocated"));
        }
        if let Some(readback) = self.readback.filter(|r| r.2 == bytes) {
            return Ok(readback);
        }
        self.destroy_readback();
        let dev = &self.gpu.0.device;
        // SAFETY: plain transfer buffer; every handle is freed on failure.
        unsafe {
            let buffer = dev.create_buffer(
                &vk::BufferCreateInfo::default()
                    .size(bytes)
                    .usage(vk::BufferUsageFlags::TRANSFER_DST)
                    .sharing_mode(vk::SharingMode::EXCLUSIVE),
                None,
            )?;
            let requirements = dev.get_buffer_memory_requirements(buffer);
            let coherent =
                vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT;
            let cached =
                vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_CACHED;
            // Cached system memory: the CPU reads it ~10× faster than
            // uncached (or ReBAR video) memory.
            let kind = match self
                .gpu
                .memory_type(
                    requirements.memory_type_bits,
                    coherent | vk::MemoryPropertyFlags::HOST_CACHED,
                )
                .or_else(|_| self.gpu.memory_type(requirements.memory_type_bits, cached))
                .or_else(|_| self.gpu.memory_type(requirements.memory_type_bits, coherent))
            {
                Ok(kind) => kind,
                Err(error) => {
                    dev.destroy_buffer(buffer, None);
                    return Err(error);
                }
            };
            let memory = match dev.allocate_memory(
                &vk::MemoryAllocateInfo::default()
                    .allocation_size(requirements.size)
                    .memory_type_index(kind),
                None,
            ) {
                Ok(memory) => memory,
                Err(error) => {
                    dev.destroy_buffer(buffer, None);
                    return Err(error.into());
                }
            };
            if let Err(error) = dev.bind_buffer_memory(buffer, memory, 0) {
                dev.destroy_buffer(buffer, None);
                dev.free_memory(memory, None);
                return Err(error.into());
            }
            self.readback = Some((buffer, memory, bytes));
        }
        Ok(self.readback.expect("just created"))
    }

    fn destroy_canvases(&mut self) {
        if self.canvases.is_empty() {
            return;
        }
        let _ = self.gpu.quiesce_lifecycle();
        for view in self.canvas_views.drain(..) {
            // SAFETY: device idle; the view is no longer referenced.
            unsafe { self.gpu.0.device.destroy_image_view(view, None) };
        }
        self.canvases.clear();
    }

    /// Canvas size in pixels.
    pub fn size(&self) -> (u32, u32) {
        self.canvases
            .first()
            .map_or((0, 0), |canvas| (canvas.width, canvas.height))
    }

    /// Replaces the canvases with new ones of `width`×`height`. Exports and
    /// registrations of the old canvases must be dropped by the caller.
    pub fn resize(&mut self, width: u32, height: u32) -> Result<(), GpuError> {
        if !valid_canvas_size(width, height) {
            return Err(GpuError::Invalid("spectator size must be even and >= 16"));
        }
        if self.canvases.len() == SPECTATOR_CANVAS_SLOTS && self.size() == (width, height) {
            return Ok(());
        }
        self.create_canvases(width, height)
    }

    /// Canvas `slot` (`0..SPECTATOR_CANVAS_SLOTS`).
    pub fn canvas(&self, slot: usize) -> Option<&ExportedDmaBufRgba> {
        self.canvases.get(slot)
    }

    /// Exports canvas `slot` as a DMA-BUF registration with `image_id`.
    pub fn export_canvas(
        &self,
        slot: usize,
        image_id: u64,
    ) -> Result<(RegisterImageMsg, OwnedFd), GpuError> {
        self.canvases
            .get(slot)
            .ok_or(GpuError::Invalid("spectator canvas slot out of range"))?
            .export_dmabuf(image_id)
    }

    /// Imports the game eye image of a registration (a duplicate of the fd the
    /// main composition imported). Returns an evicted image id, if any.
    pub fn register_eye(
        &mut self,
        msg: &RegisterImageMsg,
        dmabuf_fd: OwnedFd,
    ) -> Result<Option<u64>, GpuError> {
        if !msg.is_well_formed() || msg.sample_count != 1 {
            return Err(GpuError::Invalid("malformed spectator eye registration"));
        }
        let mut offsets = [0_u64; 4];
        let mut strides = [0_u64; 4];
        for i in 0..4 {
            offsets[i] = u64::from(msg.offsets[i]);
            strides[i] = u64::from(msg.strides[i]);
        }
        let desc = ExternalDmaBufPlaneDesc {
            width: msg.width,
            height: msg.height,
            vk_format: vk::Format::from_raw(msg.vk_format as i32),
            sample_count: vk::SampleCountFlags::from_raw(msg.sample_count),
            drm_modifier: msg.drm_modifier,
            plane_count: msg.plane_count,
            offsets,
            strides,
            mem_size: msg.mem_size,
        };
        let imported =
            import_dmabuf_image(&self.gpu, &desc, vk::ImageUsageFlags::SAMPLED, dmabuf_fd)?;
        if let Some((evicted_id, evicted)) = self.eyes.insert_or_evict(msg.image_id, imported) {
            self.gpu.quiesce_lifecycle()?;
            drop(evicted);
            return Ok(Some(evicted_id));
        }
        Ok(None)
    }

    /// Drops an eye image; `true` if it was registered.
    pub fn unregister_eye(&mut self, image_id: u64) -> Result<bool, GpuError> {
        if let Some(removed) = self.eyes.remove(image_id) {
            self.gpu.quiesce_lifecycle()?;
            drop(removed);
            return Ok(true);
        }
        Ok(false)
    }

    /// Whether the eye image `image_id` is registered.
    pub fn has_eye(&self, image_id: u64) -> bool {
        self.eyes.get(image_id).is_some()
    }

    /// GPU time of the last [`Self::render`], when the device reports it.
    pub fn last_gpu_time(&self) -> Option<Duration> {
        self.last_gpu_ns.map(Duration::from_nanos)
    }

    /// Draws `eye` seen through `view` into canvas `slot` and waits for it.
    ///
    /// Must run after the main composition of the same frame has completed:
    /// the eye is read without waiting on the game's acquire fence.
    pub fn render(
        &mut self,
        eye: &SubmitEyeMsg,
        view: &SpectatorView,
        slot: usize,
    ) -> Result<(), GpuError> {
        self.render_inner(eye, view, slot, None)
    }

    /// Like [`Self::render`], and also copies the picture, as tightly packed
    /// RGBA rows, into `pixels` through a host-cached buffer (one GPU copy in
    /// the same submission; for shared-memory readers).
    pub fn render_and_read(
        &mut self,
        eye: &SubmitEyeMsg,
        view: &SpectatorView,
        slot: usize,
        pixels: &mut Vec<u8>,
    ) -> Result<(), GpuError> {
        self.render_inner(eye, view, slot, Some(pixels))
    }

    fn render_inner(
        &mut self,
        eye: &SubmitEyeMsg,
        view: &SpectatorView,
        slot: usize,
        pixels: Option<&mut Vec<u8>>,
    ) -> Result<(), GpuError> {
        if !eye.is_well_formed() {
            return Err(GpuError::Invalid("malformed spectator eye"));
        }
        if slot >= self.canvases.len() {
            return Err(GpuError::Invalid("spectator canvas slot out of range"));
        }
        let fov_ok = |f: [f32; 4]| {
            f.iter().all(|v| v.is_finite()) && (f[1] - f[0]) > 1.0e-6 && (f[2] - f[3]) > 1.0e-6
        };
        if !fov_ok(view.src_fov_tan) || !fov_ok(view.out_fov_tan) {
            return Err(GpuError::Invalid("spectator field of view is degenerate"));
        }
        if view
            .camera_to_eye
            .iter()
            .flatten()
            .any(|value| !value.is_finite())
        {
            return Err(GpuError::Invalid("spectator rotation is not finite"));
        }
        let (src_image, src_view, src_linear, src_size) = {
            let meta = self
                .eyes
                .touch_and_get(eye.image_id)
                .ok_or(GpuError::Invalid("spectator eye image_id not registered"))?;
            (meta.image, meta.view, meta.linear_sampling, [meta.width, meta.height])
        };
        let readback = if pixels.is_some() {
            Some(self.ensure_readback()?)
        } else {
            None
        };
        let canvas = &self.canvases[slot];
        let out_size = [canvas.width, canvas.height];
        let canvas_image = canvas.image;
        let canvas_view = self.canvas_views[slot];

        // Footprint of one output pixel in eye pixels (max of x/y at the centre).
        let src_px_per_tan_x = src_size[0] as f32 * (eye.uv_bounds[2] - eye.uv_bounds[0]).abs()
            / (view.src_fov_tan[1] - view.src_fov_tan[0]);
        let out_px_per_tan_x = out_size[0] as f32 / (view.out_fov_tan[1] - view.out_fov_tan[0]);
        let src_px_per_tan_y = src_size[1] as f32 * (eye.uv_bounds[3] - eye.uv_bounds[1]).abs()
            / (view.src_fov_tan[2] - view.src_fov_tan[3]);
        let out_px_per_tan_y = out_size[1] as f32 / (view.out_fov_tan[2] - view.out_fov_tan[3]);
        let ratio = (src_px_per_tan_x / out_px_per_tan_x).max(src_px_per_tan_y / out_px_per_tan_y);
        let taps = if ratio > 1.5 { 4 } else { 1 };
        let row = |r: [f32; 3]| [r[0], r[1], r[2], 0.0];
        let push = SpectatorPushConstants {
            bounds: eye.uv_bounds,
            src_fov: view.src_fov_tan,
            out_fov: view.out_fov_tan,
            rot0: row(view.camera_to_eye[0]),
            rot1: row(view.camera_to_eye[1]),
            rot2: row(view.camera_to_eye[2]),
            out_size,
            src_size,
            linear_src: u32::from(src_linear),
            taps,
        };

        let dev = &self.gpu.0.device;
        let src_info = [vk::DescriptorImageInfo::default()
            .sampler(self.sampler)
            .image_view(src_view)
            .image_layout(vk::ImageLayout::GENERAL)];
        let dst_info = [vk::DescriptorImageInfo::default()
            .image_view(canvas_view)
            .image_layout(vk::ImageLayout::GENERAL)];
        let writes = [
            vk::WriteDescriptorSet::default()
                .dst_set(self.descriptor_set)
                .dst_binding(0)
                .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                .image_info(&src_info),
            vk::WriteDescriptorSet::default()
                .dst_set(self.descriptor_set)
                .dst_binding(1)
                .descriptor_type(vk::DescriptorType::STORAGE_IMAGE)
                .image_info(&dst_info),
        ];
        let _guard = self
            .gpu
            .0
            .queue_lock
            .lock()
            .map_err(|_| GpuError::Invalid("queue lock poisoned"))?;
        let external_family = self.gpu.external_queue_family();
        // SAFETY: every handle is live, the previous submission was waited on
        // and the queue is serialized by `queue_lock`.
        unsafe {
            dev.update_descriptor_sets(&writes, &[]);
            dev.reset_command_buffer(self.cmd, vk::CommandBufferResetFlags::empty())?;
            dev.begin_command_buffer(
                self.cmd,
                &vk::CommandBufferBeginInfo::default()
                    .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
            )?;
            if let Some(pool) = self.timestamp_pool {
                dev.cmd_reset_query_pool(self.cmd, pool, 0, 2);
                dev.cmd_write_timestamp(self.cmd, vk::PipelineStageFlags::TOP_OF_PIPE, pool, 0);
            }
            // Acquire the imported eye image from the external/compositor owner
            // in GENERAL layout without discarding its contents, and transition/
            // re-acquire the output canvas (previous contents are discarded).
            let (canvas_src_q, canvas_dst_q) = if self.canvas_released[slot] {
                (external_family, self.gpu.0.queue_family)
            } else {
                (vk::QUEUE_FAMILY_IGNORED, vk::QUEUE_FAMILY_IGNORED)
            };
            let before = [
                vk::ImageMemoryBarrier::default()
                    .image(src_image)
                    .old_layout(vk::ImageLayout::GENERAL)
                    .new_layout(vk::ImageLayout::GENERAL)
                    .src_queue_family_index(external_family)
                    .dst_queue_family_index(self.gpu.0.queue_family)
                    .src_access_mask(vk::AccessFlags::empty())
                    .dst_access_mask(vk::AccessFlags::SHADER_READ)
                    .subresource_range(color_range()),
                vk::ImageMemoryBarrier::default()
                    .image(canvas_image)
                    .old_layout(vk::ImageLayout::UNDEFINED)
                    .new_layout(vk::ImageLayout::GENERAL)
                    .src_queue_family_index(canvas_src_q)
                    .dst_queue_family_index(canvas_dst_q)
                    .src_access_mask(vk::AccessFlags::empty())
                    .dst_access_mask(vk::AccessFlags::SHADER_WRITE)
                    .subresource_range(color_range()),
            ];
            dev.cmd_pipeline_barrier(
                self.cmd,
                vk::PipelineStageFlags::TOP_OF_PIPE,
                vk::PipelineStageFlags::COMPUTE_SHADER,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                &before,
            );
            dev.cmd_bind_pipeline(self.cmd, vk::PipelineBindPoint::COMPUTE, self.pipeline);
            dev.cmd_bind_descriptor_sets(
                self.cmd,
                vk::PipelineBindPoint::COMPUTE,
                self.pipeline_layout,
                0,
                &[self.descriptor_set],
                &[],
            );
            let bytes = std::slice::from_raw_parts(
                (&raw const push).cast::<u8>(),
                std::mem::size_of::<SpectatorPushConstants>(),
            );
            dev.cmd_push_constants(
                self.cmd,
                self.pipeline_layout,
                vk::ShaderStageFlags::COMPUTE,
                0,
                bytes,
            );
            dev.cmd_dispatch(
                self.cmd,
                out_size[0].div_ceil(8),
                out_size[1].div_ceil(8),
                1,
            );
            if let Some((buffer, _, _)) = readback {
                let to_copy = [vk::ImageMemoryBarrier::default()
                    .image(canvas_image)
                    .old_layout(vk::ImageLayout::GENERAL)
                    .new_layout(vk::ImageLayout::GENERAL)
                    .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                    .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                    .src_access_mask(vk::AccessFlags::SHADER_WRITE)
                    .dst_access_mask(vk::AccessFlags::TRANSFER_READ)
                    .subresource_range(color_range())];
                dev.cmd_pipeline_barrier(
                    self.cmd,
                    vk::PipelineStageFlags::COMPUTE_SHADER,
                    vk::PipelineStageFlags::TRANSFER,
                    vk::DependencyFlags::empty(),
                    &[],
                    &[],
                    &to_copy,
                );
                let region = vk::BufferImageCopy::default()
                    .buffer_row_length(out_size[0])
                    .buffer_image_height(out_size[1])
                    .image_subresource(
                        vk::ImageSubresourceLayers::default()
                            .aspect_mask(vk::ImageAspectFlags::COLOR)
                            .layer_count(1),
                    )
                    .image_extent(vk::Extent3D {
                        width: out_size[0],
                        height: out_size[1],
                        depth: 1,
                    });
                dev.cmd_copy_image_to_buffer(
                    self.cmd,
                    canvas_image,
                    vk::ImageLayout::GENERAL,
                    buffer,
                    &[region],
                );
                let to_host = [vk::BufferMemoryBarrier::default()
                    .buffer(buffer)
                    .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                    .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                    .src_access_mask(vk::AccessFlags::TRANSFER_WRITE)
                    .dst_access_mask(vk::AccessFlags::HOST_READ)
                    .size(vk::WHOLE_SIZE)];
                dev.cmd_pipeline_barrier(
                    self.cmd,
                    vk::PipelineStageFlags::TRANSFER,
                    vk::PipelineStageFlags::HOST,
                    vk::DependencyFlags::empty(),
                    &[],
                    &to_host,
                    &[],
                );
            }
            // Hand the eye back to external/compositor and the canvas to its
            // other users (encoder import, OBS, host).
            let (after_src_stage, canvas_src_access) = if readback.is_some() {
                (
                    vk::PipelineStageFlags::COMPUTE_SHADER | vk::PipelineStageFlags::TRANSFER,
                    vk::AccessFlags::SHADER_WRITE | vk::AccessFlags::TRANSFER_READ,
                )
            } else {
                (
                    vk::PipelineStageFlags::COMPUTE_SHADER,
                    vk::AccessFlags::SHADER_WRITE,
                )
            };
            let after = [
                vk::ImageMemoryBarrier::default()
                    .image(src_image)
                    .old_layout(vk::ImageLayout::GENERAL)
                    .new_layout(vk::ImageLayout::GENERAL)
                    .src_queue_family_index(self.gpu.0.queue_family)
                    .dst_queue_family_index(external_family)
                    .src_access_mask(vk::AccessFlags::empty())
                    .dst_access_mask(vk::AccessFlags::empty())
                    .subresource_range(color_range()),
                vk::ImageMemoryBarrier::default()
                    .image(canvas_image)
                    .old_layout(vk::ImageLayout::GENERAL)
                    .new_layout(vk::ImageLayout::GENERAL)
                    .src_queue_family_index(self.gpu.0.queue_family)
                    .dst_queue_family_index(external_family)
                    .src_access_mask(canvas_src_access)
                    .dst_access_mask(vk::AccessFlags::empty())
                    .subresource_range(color_range()),
            ];
            dev.cmd_pipeline_barrier(
                self.cmd,
                after_src_stage,
                vk::PipelineStageFlags::BOTTOM_OF_PIPE,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                &after,
            );
            if let Some(pool) = self.timestamp_pool {
                dev.cmd_write_timestamp(self.cmd, vk::PipelineStageFlags::BOTTOM_OF_PIPE, pool, 1);
            }
            dev.end_command_buffer(self.cmd)?;
            dev.reset_fences(&[self.fence])?;
            let cmds = [self.cmd];
            let submit = vk::SubmitInfo::default().command_buffers(&cmds);
            dev.queue_submit(self.gpu.0.queue, &[submit], self.fence)?;
            if let Err(err) = dev.wait_for_fences(&[self.fence], true, 1_000_000_000) {
                let _ = dev.device_wait_idle();
                return Err(err.into());
            }
            self.canvas_released[slot] = true;
            self.last_gpu_ns = self.timestamp_pool.and_then(|pool| {
                let mut timestamps = [0_u64; 2];
                dev.get_query_pool_results(
                    pool,
                    0,
                    &mut timestamps,
                    vk::QueryResultFlags::TYPE_64 | vk::QueryResultFlags::WAIT,
                )
                .ok()?;
                let bits = self.gpu.0.timestamp_valid_bits.min(64);
                let mask = if bits == 64 {
                    u64::MAX
                } else {
                    (1_u64 << bits) - 1
                };
                let delta = timestamps[1].wrapping_sub(timestamps[0]) & mask;
                let ns = delta as f64 * f64::from(self.gpu.0.timestamp_period);
                (ns.is_finite() && ns >= 0.0).then_some(ns as u64)
            });
        }
        drop(_guard);
        if let (Some((_, memory, bytes)), Some(pixels)) = (readback, pixels) {
            let len = usize::try_from(bytes).map_err(|_| GpuError::Invalid("readback size"))?;
            pixels.resize(len, 0);
            let dev = &self.gpu.0.device;
            // SAFETY: the copy finished (fence waited); host-visible memory
            // mapped for this read only, then unmapped.
            unsafe {
                let mapped =
                    dev.map_memory(memory, 0, vk::WHOLE_SIZE, vk::MemoryMapFlags::empty())?;
                let range = vk::MappedMemoryRange::default()
                    .memory(memory)
                    .offset(0)
                    .size(vk::WHOLE_SIZE);
                let inv = dev.invalidate_mapped_memory_ranges(&[range]);
                if inv.is_ok() {
                    std::ptr::copy_nonoverlapping(mapped.cast::<u8>(), pixels.as_mut_ptr(), len);
                }
                dev.unmap_memory(memory);
                inv?;
            }
        }
        Ok(())
    }
}

/// Even sides of at least 16 pixels.
fn valid_canvas_size(width: u32, height: u32) -> bool {
    width >= 16 && height >= 16 && width.is_multiple_of(2) && height.is_multiple_of(2)
}

fn color_range() -> vk::ImageSubresourceRange {
    vk::ImageSubresourceRange::default()
        .aspect_mask(vk::ImageAspectFlags::COLOR)
        .level_count(1)
        .layer_count(1)
}

impl Drop for SpectatorRenderer {
    fn drop(&mut self) {
        let _ = self.gpu.quiesce_lifecycle();
        self.destroy_readback();
        self.destroy_canvases();
        self.eyes.clear();
        let dev = &self.gpu.0.device;
        // SAFETY: device idle; null handles are ignored by Vulkan destroy calls.
        unsafe {
            if let Some(pool) = self.timestamp_pool.take() {
                dev.destroy_query_pool(pool, None);
            }
            dev.destroy_fence(self.fence, None);
            dev.destroy_command_pool(self.cmd_pool, None);
            dev.destroy_pipeline(self.pipeline, None);
            dev.destroy_pipeline_layout(self.pipeline_layout, None);
            dev.destroy_descriptor_pool(self.descriptor_pool, None);
            dev.destroy_descriptor_set_layout(self.descriptor_layout, None);
            dev.destroy_sampler(self.sampler, None);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn approx(a: f32, b: f32) -> bool {
        (a - b).abs() < 1.0e-4
    }

    fn yaw(deg: f32) -> [f32; 4] {
        let h = deg.to_radians() * 0.5;
        [0.0, h.sin(), 0.0, h.cos()]
    }

    fn apply(m: &[[f32; 3]; 3], v: [f32; 3]) -> [f32; 3] {
        [
            m[0][0] * v[0] + m[0][1] * v[1] + m[0][2] * v[2],
            m[1][0] * v[0] + m[1][1] * v[1] + m[1][2] * v[2],
            m[2][0] * v[0] + m[2][1] * v[1] + m[2][2] * v[2],
        ]
    }

    #[test]
    fn push_constants_fit_and_match_the_shader_layout() {
        assert_eq!(std::mem::size_of::<SpectatorPushConstants>(), 120);
        assert!(std::mem::size_of::<SpectatorPushConstants>() <= 128);
    }

    #[test]
    fn same_orientation_is_identity() {
        let m = camera_to_eye(yaw(30.0), yaw(30.0));
        for (i, row) in m.iter().enumerate() {
            for (j, value) in row.iter().enumerate() {
                assert!(approx(*value, if i == j { 1.0 } else { 0.0 }), "{m:?}");
            }
        }
    }

    #[test]
    fn camera_left_of_the_head_sees_the_left_part_of_the_eye() {
        // The head turned 10° right of the camera (negative yaw = right): the
        // camera's forward ray lands left of the eye centre (negative x).
        let m = camera_to_eye(yaw(-10.0), yaw(0.0));
        let ray = apply(&m, [0.0, 0.0, -1.0]);
        let tan_x = ray[0] / -ray[2];
        assert!(approx(tan_x, -(10.0_f32.to_radians().tan())), "{tan_x}");
        assert!(approx(ray[1], 0.0));
    }

    #[test]
    fn spectator_fov_is_centred_and_keeps_the_aspect() {
        let src = [-1.15, 1.0, 1.11, -1.19];
        let f = spectator_fov(src, 1920, 1080, SPECTATOR_FOV_ZOOM);
        assert!(approx(f[0], -f[1]) && approx(f[2], -f[3]));
        assert!(approx((f[1] - f[0]) / (f[2] - f[3]), 1920.0 / 1080.0));
        assert!(f[1] <= 1.0 * SPECTATOR_FOV_ZOOM + 1.0e-6);
        let square = spectator_fov(src, 1080, 1080, SPECTATOR_FOV_ZOOM);
        // Height limited by min(up, down) = 1.11.
        assert!(approx(square[2], 1.0 * SPECTATOR_FOV_ZOOM));
        assert!(approx(square[1], square[2]));
    }

    /// Writes a horizontal gradient eye, renders it straight and rotated and
    /// checks the canvas against the expected reprojection.
    #[test]
    fn renders_aligned_and_rotated_views_on_hardware() {
        let Ok(gpu) = GpuDevice::create_external() else {
            return;
        };
        let (w, h) = (256_u32, 256_u32);
        let mut rgba = vec![0_u8; (w * h * 4) as usize];
        for y in 0..h {
            for x in 0..w {
                let i = ((y * w + x) * 4) as usize;
                rgba[i] = x as u8;
                rgba[i + 1] = y as u8;
                rgba[i + 2] = 128;
                rgba[i + 3] = 255;
            }
        }
        let source = ExportedDmaBufRgba::create_and_upload(&gpu, w, h, &rgba).unwrap();
        let (msg, fd) = source.export_dmabuf(7).unwrap();
        let Ok(mut renderer) = SpectatorRenderer::new(&gpu, 128, 64) else {
            return;
        };
        assert_eq!(renderer.register_eye(&msg, fd).unwrap(), None);
        assert!(renderer.has_eye(7));
        let eye = SubmitEyeMsg {
            frame_id: 1,
            eye: 0,
            image_id: 7,
            uv_bounds: [0.0, 0.0, 1.0, 1.0],
            pose_sequence: 1,
            submitted_at_pc_ns: 0,
            has_acquire_sync_fd: false,
            render_work_ns: 0,
            deadline_missed: false,
        };
        let src_fov = [-1.0, 1.0, 1.0, -1.0];
        // Output covers the middle half horizontally and a quarter vertically.
        let out_fov = [-0.5, 0.5, 0.25, -0.25];
        let mut pixels = Vec::new();
        renderer
            .render_and_read(&eye, &SpectatorView::aligned(src_fov, out_fov), 0, &mut pixels)
            .unwrap();
        let at = |pixels: &[u8], x: u32, y: u32| {
            let i = ((y * 128 + x) * 4) as usize;
            [pixels[i], pixels[i + 1], pixels[i + 2], pixels[i + 3]]
        };
        // Centre of the canvas = centre of the eye.
        let c = at(&pixels, 64, 32);
        assert!((i32::from(c[0]) - 128).abs() <= 2, "{c:?}");
        assert!((i32::from(c[1]) - 128).abs() <= 2, "{c:?}");
        assert_eq!(c[3], 255);
        // Left edge of the canvas = tan -0.5 = eye u 0.25.
        let l = at(&pixels, 0, 32);
        assert!((i32::from(l[0]) - 64).abs() <= 3, "{l:?}");

        // Camera turned 10° left of the head: the centre now shows the eye
        // left of its centre.
        let view = SpectatorView {
            src_fov_tan: src_fov,
            out_fov_tan: out_fov,
            camera_to_eye: camera_to_eye(yaw(0.0), yaw(10.0)),
        };
        renderer.render_and_read(&eye, &view, 1, &mut pixels).unwrap();
        let expected_u = 0.5 - 0.5 * 10.0_f32.to_radians().tan();
        let c = at(&pixels, 64, 32);
        assert!(
            (f32::from(c[0]) - expected_u * 256.0).abs() <= 3.0,
            "{c:?} vs {}",
            expected_u * 256.0
        );
        assert!(renderer.unregister_eye(7).unwrap());
    }

    fn gradient_eye(gpu: &GpuDevice, w: u32, h: u32) -> ExportedDmaBufRgba {
        let rgba: Vec<u8> = (0..h)
            .flat_map(|y| (0..w).flat_map(move |x| [(x % 256) as u8, (y % 256) as u8, 128, 255]))
            .collect();
        ExportedDmaBufRgba::create_and_upload(gpu, w, h, &rgba).unwrap()
    }

    fn left_eye(image_id: u64) -> SubmitEyeMsg {
        SubmitEyeMsg {
            frame_id: 1,
            eye: 0,
            image_id,
            uv_bounds: [0.0, 0.0, 1.0, 1.0],
            pose_sequence: 1,
            submitted_at_pc_ns: 0,
            has_acquire_sync_fd: false,
            render_work_ns: 0,
            deadline_missed: false,
        }
    }

    /// Plan criterion: the pass costs at most 0.3 ms at 1080p from a
    /// Quest-sized eye (median of 20 runs, GPU timestamps).
    #[test]
    fn spectator_1080p_pass_is_cheap_on_hardware() {
        let Ok(gpu) = GpuDevice::create_external() else {
            return;
        };
        // A Quest-sized eye in video memory, like the game's: drawn by a
        // first renderer from a small uploaded gradient.
        let small = gradient_eye(&gpu, 256, 256);
        let (small_msg, small_fd) = small.export_dmabuf(10).unwrap();
        let Ok(mut eye_maker) = SpectatorRenderer::new(&gpu, 2_064, 2_208) else {
            return;
        };
        eye_maker.register_eye(&small_msg, small_fd).unwrap();
        let unit = [-1.0, 1.0, 1.0, -1.0];
        eye_maker
            .render(&left_eye(10), &SpectatorView::aligned(unit, unit), 0)
            .unwrap();
        let (msg, fd) = eye_maker.export_canvas(0, 11).unwrap();
        let mut renderer = SpectatorRenderer::new(&gpu, 1_920, 1_080).unwrap();
        renderer.register_eye(&msg, fd).unwrap();
        let src = [-1.15, 1.0, 1.11, -1.19];
        let view = SpectatorView {
            src_fov_tan: src,
            out_fov_tan: spectator_fov(src, 1_920, 1_080, SPECTATOR_FOV_ZOOM),
            camera_to_eye: camera_to_eye(yaw(2.0), yaw(0.0)),
        };
        let mut times = Vec::new();
        for i in 0..20 {
            renderer
                .render(&left_eye(11), &view, i % SPECTATOR_CANVAS_SLOTS)
                .unwrap();
            if let Some(t) = renderer.last_gpu_time() {
                times.push(t);
            }
        }
        if times.is_empty() {
            return;
        }
        times.sort();
        let median = times[times.len() / 2];
        assert!(median <= Duration::from_micros(300), "median {median:?}");
    }

    /// The clip encoder samples a canvas through the desktop path.
    #[test]
    fn canvas_encodes_through_the_desktop_path_on_hardware() {
        use crate::dmabuf::{CompositorRenderParams, DesktopCompose, ZeroCopyVideoSession};
        use snail_core::{ClockDomain, FrameId, TimestampNs};
        let render_node = std::path::Path::new("/dev/dri/renderD128");
        if !render_node.exists() {
            return;
        }
        let Ok(gpu) = GpuDevice::create_external() else {
            return;
        };
        if !crate::supports_vaapi_codec(render_node, crate::VaapiCodec::H264)
            && !crate::supports_nvenc_codec(&gpu, crate::VaapiCodec::H264)
        {
            return;
        }
        let source = gradient_eye(&gpu, 512, 512);
        let (msg, fd) = source.export_dmabuf(21).unwrap();
        let mut renderer = SpectatorRenderer::new(&gpu, 640, 360).unwrap();
        renderer.register_eye(&msg, fd).unwrap();
        let src = [-1.0, 1.0, 1.0, -1.0];
        let view = SpectatorView::aligned(src, spectator_fov(src, 640, 360, 0.85));
        renderer.render(&left_eye(21), &view, 2).unwrap();

        let mut session =
            ZeroCopyVideoSession::open(&gpu, render_node, 640, 360, 60, 8_000_000).unwrap();
        let canvas_id = 0x4000_0000_0000_0100;
        let (canvas_msg, canvas_fd) = renderer.export_canvas(2, canvas_id).unwrap();
        session.register_image(&canvas_msg, canvas_fd).unwrap();
        let params = CompositorRenderParams {
            desktop: Some(DesktopCompose::whole(canvas_id)),
            ..CompositorRenderParams::default()
        };
        let (au, _) = session
            .compose_and_encode_composited_gop(
                None,
                None,
                None,
                None,
                FrameId::new(1),
                TimestampNs::new(ClockDomain::Pc, 1_000_000),
                &params,
                true,
                true,
            )
            .unwrap();
        assert_eq!(
            au.dependency,
            snail_codec::AccessUnitDependency::Independent
        );
        assert!(au.bytes.len() > 100);
    }
}

#[cfg(test)]
mod av1_tests {
    use super::*;
    use crate::dmabuf::{CompositorRenderParams, DesktopCompose, ZeroCopyVideoSession};
    use snail_core::{ClockDomain, FrameId, TimestampNs};

    /// AV1 encode of the spectator canvas on hardware; the stream is written
    /// with temporal delimiters to `$SNAILXR_AV1_OUT` (default: a temp file)
    /// and decoded by ffmpeg when it is installed.
    #[test]
    fn canvas_encodes_as_av1_on_hardware() {
        let render_node = std::path::Path::new("/dev/dri/renderD128");
        if !render_node.exists()
            || !crate::supports_vaapi_codec(render_node, crate::VaapiCodec::Av1)
        {
            return;
        }
        let Ok(gpu) = GpuDevice::create_external() else {
            return;
        };
        let (w, h) = (640_u32, 368_u32);
        let rgba: Vec<u8> = (0..512_u32)
            .flat_map(|y| {
                (0..512_u32)
                    .flat_map(move |x| [(x / 2) as u8, (y / 2) as u8, ((x ^ y) & 0xff) as u8, 255])
            })
            .collect();
        let source = ExportedDmaBufRgba::create_and_upload(&gpu, 512, 512, &rgba).unwrap();
        let (msg, fd) = source.export_dmabuf(31).unwrap();
        let mut renderer = SpectatorRenderer::new(&gpu, w, h).unwrap();
        renderer.register_eye(&msg, fd).unwrap();
        let mut session = ZeroCopyVideoSession::open_with_codec(
            &gpu,
            render_node,
            crate::VaapiCodec::Av1,
            w,
            h,
            60,
            4_000_000,
        )
        .unwrap();
        let canvas_id = 0x4000_0000_0000_0200;
        let (canvas_msg, canvas_fd) = renderer.export_canvas(0, canvas_id).unwrap();
        session.register_image(&canvas_msg, canvas_fd).unwrap();
        let src = [-1.0, 1.0, 1.0, -1.0];
        let mut stream = Vec::new();
        let mut keyframes = 0;
        for i in 0..30_u64 {
            let yaw = (i as f32 * 0.01).sin() * 0.2;
            let view = SpectatorView {
                src_fov_tan: src,
                out_fov_tan: spectator_fov(src, w, h, 0.85),
                camera_to_eye: camera_to_eye(
                    [0.0, 0.0, 0.0, 1.0],
                    [0.0, yaw.sin(), 0.0, yaw.cos()],
                ),
            };
            renderer.render(&left_eye_av1(31), &view, 0).unwrap();
            let params = CompositorRenderParams {
                desktop: Some(DesktopCompose::whole(canvas_id)),
                ..CompositorRenderParams::default()
            };
            let (au, _) = session
                .compose_and_encode_composited_gop(
                    None,
                    None,
                    None,
                    None,
                    FrameId::new(i + 1),
                    TimestampNs::new(ClockDomain::Pc, 1_000_000 + i * 16_666_667),
                    &params,
                    true,
                    i == 0 || i == 15,
                )
                .unwrap();
            if au.dependency == snail_codec::AccessUnitDependency::Independent {
                keyframes += 1;
                // The sequence header OBU (type 1) leads every keyframe.
                assert_eq!((au.bytes[0] >> 3) & 0x0f, 1, "{:02x?}", &au.bytes[..8]);
            }
            // Raw OBUs: the `obu` demuxer wants a delimiter per temporal unit.
            stream.extend_from_slice(&[0x12, 0x00]);
            stream.extend_from_slice(&au.bytes);
        }
        assert_eq!(keyframes, 2);
        let path = std::env::var_os("SNAILXR_AV1_OUT")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| {
                std::env::temp_dir().join(format!("snailxr-av1-{}.obu", std::process::id()))
            });
        std::fs::write(&path, &stream).unwrap();
        let ffmpeg = std::process::Command::new("ffmpeg")
            .args(["-v", "error", "-nostdin", "-f", "obu", "-i"])
            .arg(&path)
            .args(["-f", "null", "-"])
            .output();
        if let Ok(out) = ffmpeg {
            let errors = String::from_utf8_lossy(&out.stderr);
            assert!(out.status.success() && errors.trim().is_empty(), "{errors}");
        }
        if std::env::var_os("SNAILXR_AV1_OUT").is_none() {
            let _ = std::fs::remove_file(path);
        }
    }

    fn left_eye_av1(image_id: u64) -> SubmitEyeMsg {
        SubmitEyeMsg {
            frame_id: 1,
            eye: 0,
            image_id,
            uv_bounds: [0.0, 0.0, 1.0, 1.0],
            pose_sequence: 1,
            submitted_at_pc_ns: 0,
            has_acquire_sync_fd: false,
            render_work_ns: 0,
            deadline_missed: false,
        }
    }
}
