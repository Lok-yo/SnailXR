//! SSW motion estimation in Vulkan compute (plan PR-5): the GPU form of
//! [`snail_ssw::estimate`] with [`Scan::Parallel`].
//!
//! Stages, one dispatch each with both eyes at once (`assets/ssw_motion.comp`):
//! rotation pre-warp of the previous frame → luma row sums → pyramid →
//! exhaustive search at the coarsest level → parallel 3DRS passes per level
//! → ½/¼-pixel refinement → confidence → 3×3 vector median. The block
//! results are read back and quantized by [`snail_ssw::finish`], the same
//! code the CPU reference ends with, so both produce a [`MotionField`]
//! through one path.
//!
//! Input is either CPU planes ([`GpuMotionEstimator::push_planes`], for the
//! lab and tests) or the composited NV12 luma straight from the GPU
//! ([`GpuMotionEstimator::push_sbs_luma`], halved by `assets/ssw_halve.comp`),
//! which is what the server uses (PR-6). Each call is one synchronous
//! submission; overlapping it with encoding is PR-6's job.

use std::io::Cursor;
use std::time::Instant;

use ash::vk;
use snail_ssw::{
    finish, temporal_qpel, Estimate, EstimatorConfig, EyeIntrinsics, EyeRaw, FieldShape,
    MotionField, PlaneRef, Quat,
};

use crate::device::{GpuDevice, GpuError};
use crate::dmabuf::ImportedDmaBufImage;

const MOTION_SPV: &[u8] = include_bytes!("../assets/ssw_motion.spv");
const HALVE_SPV: &[u8] = include_bytes!("../assets/ssw_halve.spv");

const MODE_PREWARP: u32 = 0;
const MODE_DOWNSAMPLE: u32 = 1;
const MODE_ROWSUM: u32 = 2;
const MODE_EXHAUSTIVE: u32 = 3;
const MODE_PASS: u32 = 4;
const MODE_REFINE: u32 = 5;
const MODE_CONFIDENCE: u32 = 6;
const MODE_MEDIAN: u32 = 7;
const NO_SLOT: u32 = u32::MAX;

/// Vector slots in the `vecs` buffer.
const SLOT_ZERO: u32 = 0;
const SLOT_TEMPORAL: u32 = 1;
const SLOT_WORK: [u32; 3] = [2, 3, 4];
const SLOT_OUT: u32 = 5;
const SLOTS: u32 = 6;

/// Bytes of the `Params` storage buffer (std430, see the shader).
const PARAMS_WORDS: usize = 24 + 2 * 28;

/// Where everything lives in the GPU buffers, from the frame geometry alone.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Layout {
    eyes: u32,
    levels: u32,
    lw: [u32; 4],
    lh: [u32; 4],
    shape: FieldShape,
    gw: u32,
    gh: u32,
    blocks: u32,
    /// Block side in level-0 input pixels.
    block: u32,
    /// Two level-0 slots per eye: current and previous alternate.
    raw: [[u32; 2]; 2],
    /// Current-frame pyramid levels 1..; index 0 unused (it is a raw slot).
    cur: [[u32; 4]; 2],
    warp: [[u32; 4]; 2],
    valid: [u32; 2],
    pix_words: u32,
    /// Row sums: per eye `2 × height` words (current, then pre-warped).
    sums: [u32; 2],
    sums_words: u32,
}

impl Layout {
    fn new(
        eyes: usize,
        width: usize,
        height: usize,
        config: &EstimatorConfig,
    ) -> Result<Self, GpuError> {
        if !(1..=2).contains(&eyes) || width < 4 || height < 4 || width > 8192 || height > 8192 {
            return Err(GpuError::Invalid("SSW estimator: 1-2 eyes of 4..=8192 px"));
        }
        if !matches!(config.plane_scale, 1 | 2)
            || !(1..=4).contains(&config.levels)
            || config.passes == 0
            || !(0..=16).contains(&config.coarse_search_radius)
            || config.min_window == 0
            || config.min_window > 64
            || !u32::from(config.block_px).is_multiple_of(u32::from(config.plane_scale))
        {
            return Err(GpuError::Invalid(
                "SSW estimator: configuration out of range",
            ));
        }
        let scale = usize::from(config.plane_scale);
        let shape = FieldShape::covering(
            eyes as u8,
            width * scale,
            height * scale,
            config.block_px,
            config.quant,
        )
        .map_err(|_| GpuError::Invalid("SSW estimator: invalid field shape"))?;
        let levels = u32::from(config.levels);
        let mut lw = [0u32; 4];
        let mut lh = [0u32; 4];
        lw[0] = width as u32;
        lh[0] = height as u32;
        for l in 1..4 {
            lw[l] = lw[l - 1].div_ceil(2);
            lh[l] = lh[l - 1].div_ceil(2);
        }
        let mut next = 0u32;
        let mut take = |words: u32| {
            let at = next;
            next += words;
            at
        };
        let level_words = |l: usize| lw[l] * lh[l];
        let mut raw = [[0; 2]; 2];
        let mut cur = [[0; 4]; 2];
        let mut warp = [[0; 4]; 2];
        let mut valid = [0; 2];
        for e in 0..eyes {
            raw[e] = [take(level_words(0)), take(level_words(0))];
            valid[e] = take(level_words(0));
            for l in 0..levels as usize {
                warp[e][l] = take(level_words(l));
                if l > 0 {
                    cur[e][l] = take(level_words(l));
                }
            }
        }
        let (gw, gh) = (u32::from(shape.grid_w()), u32::from(shape.grid_h()));
        Ok(Self {
            eyes: eyes as u32,
            levels,
            lw,
            lh,
            shape,
            gw,
            gh,
            blocks: gw * gh,
            block: u32::from(config.block_px) / u32::from(config.plane_scale),
            raw,
            cur,
            warp,
            valid,
            pix_words: next,
            sums: [0, 2 * lh[0]],
            sums_words: 2 * lh[0] * eyes as u32,
        })
    }

    fn vec_words(&self) -> u64 {
        u64::from(SLOTS) * 2 * u64::from(self.blocks) * 2
    }

    fn slot_byte_offset(&self, slot: u32) -> u64 {
        u64::from(slot) * 2 * u64::from(self.blocks) * 8
    }
}

/// The `Params` buffer of `ssw_motion.comp` as std430 words.
fn pack_params(
    layout: &Layout,
    config: &EstimatorConfig,
    intrinsics: &[EyeIntrinsics],
    rotation: [[f32; 3]; 3],
    current_slot: usize,
) -> Vec<u32> {
    let mut w = Vec::with_capacity(PARAMS_WORDS);
    w.extend_from_slice(&layout.lw);
    w.extend_from_slice(&layout.lh);
    w.extend_from_slice(&[layout.gw, layout.gh, layout.block, layout.levels]);
    w.extend_from_slice(&[
        config.min_window as u32,
        config.coarse_search_radius as u32,
        u32::from(config.zero_border),
        layout.blocks,
    ]);
    let f = |v: f32| v.to_bits();
    w.extend_from_slice(&[
        f(config.penalty_predicted),
        f(config.penalty_update),
        f(config.flat_stddev),
        f(config.max_invalid_fraction),
    ]);
    let [t3, t2, t1] = config.confidence_residual;
    w.extend_from_slice(&[f(t3), f(t2), f(t1), 0]);
    for e in 0..2 {
        let k = intrinsics.get(e).copied().unwrap_or(intrinsics[0]);
        w.extend_from_slice(&[f(k.tan_left), f(k.tan_right), f(k.tan_up), f(k.tan_down)]);
        for row in rotation {
            w.extend_from_slice(&[f(row[0]), f(row[1]), f(row[2]), 0]);
        }
        let mut cur = layout.cur[e];
        cur[0] = layout.raw[e][current_slot];
        w.extend_from_slice(&cur);
        w.extend_from_slice(&layout.warp[e]);
        w.extend_from_slice(&[
            layout.raw[e][1 - current_slot],
            layout.valid[e],
            layout.sums[e],
            0,
        ]);
    }
    debug_assert_eq!(w.len(), PARAMS_WORDS);
    w
}

/// The order of the vector stages, as `(mode, level, pass, src, dst, coarse)`.
/// Mirrors the level loop of `snail_ssw::estimate` with `Scan::Parallel`.
fn vector_schedule(levels: u32, passes: u32) -> (Vec<[u32; 6]>, u32) {
    let mut steps = Vec::new();
    let mut current = SLOT_ZERO;
    let free = |a: u32, b: u32| {
        SLOT_WORK
            .into_iter()
            .find(|s| *s != a && *s != b)
            .expect("three work slots")
    };
    for level in (0..levels).rev() {
        let coarse = current;
        if level + 1 == levels {
            let dst = free(coarse, coarse);
            steps.push([MODE_EXHAUSTIVE, level, 0, NO_SLOT, dst, NO_SLOT]);
            current = dst;
        }
        for pass in 0..passes {
            let dst = free(coarse, current);
            steps.push([MODE_PASS, level, pass, current, dst, coarse]);
            current = dst;
        }
    }
    let dst = free(current, current);
    steps.push([MODE_REFINE, 0, 0, current, dst, NO_SLOT]);
    (steps, dst)
}

/// GPU timing of one estimate.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GpuMotionTiming {
    /// GPU time of the estimator dispatches (timestamp queries), when the
    /// queue supports them. This is `me_gpu_ms`.
    pub gpu_ns: Option<u64>,
    /// CPU wall time of the call, submission and wait included.
    pub wall_ns: u64,
}

struct Buffer {
    buffer: vk::Buffer,
    memory: vk::DeviceMemory,
    size: u64,
}

fn create_buffer(
    gpu: &GpuDevice,
    size: u64,
    usage: vk::BufferUsageFlags,
    preferred: &[vk::MemoryPropertyFlags],
) -> Result<Buffer, GpuError> {
    let dev = &gpu.0.device;
    // SAFETY: the buffer and memory are owned by the returned value or
    // destroyed on the error paths below.
    unsafe {
        let buffer = dev.create_buffer(
            &vk::BufferCreateInfo::default()
                .size(size.max(4))
                .usage(usage)
                .sharing_mode(vk::SharingMode::EXCLUSIVE),
            None,
        )?;
        let requirements = dev.get_buffer_memory_requirements(buffer);
        let Some(kind) = preferred
            .iter()
            .find_map(|flags| gpu.memory_type(requirements.memory_type_bits, *flags).ok())
        else {
            dev.destroy_buffer(buffer, None);
            return Err(GpuError::Invalid("SSW estimator: no suitable memory type"));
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
        Ok(Buffer {
            buffer,
            memory,
            size: size.max(4),
        })
    }
}

const DEVICE: &[vk::MemoryPropertyFlags] = &[
    vk::MemoryPropertyFlags::DEVICE_LOCAL,
    vk::MemoryPropertyFlags::empty(),
];
const HOST: &[vk::MemoryPropertyFlags] = &[vk::MemoryPropertyFlags::from_raw(
    vk::MemoryPropertyFlags::HOST_VISIBLE.as_raw()
        | vk::MemoryPropertyFlags::HOST_COHERENT.as_raw(),
)];
const HOST_READ: &[vk::MemoryPropertyFlags] = &[
    vk::MemoryPropertyFlags::from_raw(
        vk::MemoryPropertyFlags::HOST_VISIBLE.as_raw()
            | vk::MemoryPropertyFlags::HOST_COHERENT.as_raw()
            | vk::MemoryPropertyFlags::HOST_CACHED.as_raw(),
    ),
    vk::MemoryPropertyFlags::from_raw(
        vk::MemoryPropertyFlags::HOST_VISIBLE.as_raw()
            | vk::MemoryPropertyFlags::HOST_COHERENT.as_raw(),
    ),
];

/// Persistent GPU state of the estimator: buffers for both frames of every
/// eye, the two compute pipelines and one command buffer.
pub struct GpuMotionEstimator {
    gpu: GpuDevice,
    layout: Layout,
    config: EstimatorConfig,
    intrinsics: Vec<EyeIntrinsics>,
    pix: Buffer,
    vecs: Buffer,
    blk: Buffer,
    sums: Buffer,
    params: Buffer,
    staging: Buffer,
    readback: Buffer,
    set_layout: vk::DescriptorSetLayout,
    pipeline_layout: vk::PipelineLayout,
    pipeline: vk::Pipeline,
    halve_set_layout: vk::DescriptorSetLayout,
    halve_pipeline_layout: vk::PipelineLayout,
    halve_pipeline: vk::Pipeline,
    pool: vk::DescriptorPool,
    set: vk::DescriptorSet,
    halve_set: vk::DescriptorSet,
    cmd_pool: vk::CommandPool,
    cmd: vk::CommandBuffer,
    fence: vk::Fence,
    timestamps: Option<vk::QueryPool>,
    /// Level-0 slot (0 or 1) holding the newest frame.
    current_slot: usize,
    /// Orientations of the previous and newest frames (`None` = no frame).
    previous_q: Option<Quat>,
    current_q: Option<Quat>,
    /// Submitted by `submit_sbs_luma`, not yet waited for.
    pending: Option<Pending>,
}

impl GpuMotionEstimator {
    /// Allocates the estimator for `eyes` (1 or 2; all the same size, the
    /// input resolution: encoded / `plane_scale`). `config.scan` is ignored:
    /// the GPU always runs `Scan::Parallel`.
    pub fn new(
        gpu: &GpuDevice,
        eyes: &[EyeIntrinsics],
        config: EstimatorConfig,
    ) -> Result<Self, GpuError> {
        let first = eyes
            .first()
            .ok_or(GpuError::Invalid("SSW estimator: no eyes"))?;
        if eyes
            .iter()
            .any(|k| (k.width, k.height) != (first.width, first.height))
        {
            return Err(GpuError::Invalid("SSW estimator: eyes differ in size"));
        }
        let layout = Layout::new(eyes.len(), first.width, first.height, &config)?;
        let null = || Buffer {
            buffer: vk::Buffer::null(),
            memory: vk::DeviceMemory::null(),
            size: 0,
        };
        // Built empty first so `Drop` frees whatever was created if a later
        // step fails.
        let mut this = Self {
            gpu: gpu.clone(),
            layout,
            config,
            intrinsics: eyes.to_vec(),
            pix: null(),
            vecs: null(),
            blk: null(),
            sums: null(),
            params: null(),
            staging: null(),
            readback: null(),
            set_layout: vk::DescriptorSetLayout::null(),
            pipeline_layout: vk::PipelineLayout::null(),
            pipeline: vk::Pipeline::null(),
            halve_set_layout: vk::DescriptorSetLayout::null(),
            halve_pipeline_layout: vk::PipelineLayout::null(),
            halve_pipeline: vk::Pipeline::null(),
            pool: vk::DescriptorPool::null(),
            set: vk::DescriptorSet::null(),
            halve_set: vk::DescriptorSet::null(),
            cmd_pool: vk::CommandPool::null(),
            cmd: vk::CommandBuffer::null(),
            fence: vk::Fence::null(),
            timestamps: None,
            current_slot: 0,
            previous_q: None,
            current_q: None,
            pending: None,
        };
        let l = &this.layout;
        let storage = vk::BufferUsageFlags::STORAGE_BUFFER;
        let transfer = vk::BufferUsageFlags::TRANSFER_SRC | vk::BufferUsageFlags::TRANSFER_DST;
        let block_count = u64::from(l.blocks) * u64::from(l.eyes);
        let level0 = u64::from(l.lw[0]) * u64::from(l.lh[0]) * 4;
        let sizes = [
            u64::from(l.pix_words) * 4,
            l.vec_words() * 4,
            block_count * 12,
            u64::from(l.sums_words) * 4,
            PARAMS_WORDS as u64 * 4,
            (level0 * 2).max(block_count * 8),
            block_count * (8 + 12) + u64::from(l.sums_words) * 4,
        ];
        this.pix = create_buffer(gpu, sizes[0], storage | transfer, DEVICE)?;
        this.vecs = create_buffer(gpu, sizes[1], storage | transfer, DEVICE)?;
        this.blk = create_buffer(gpu, sizes[2], storage | transfer, DEVICE)?;
        this.sums = create_buffer(gpu, sizes[3], storage | transfer, DEVICE)?;
        this.params = create_buffer(gpu, sizes[4], storage, HOST)?;
        this.staging = create_buffer(gpu, sizes[5], vk::BufferUsageFlags::TRANSFER_SRC, HOST)?;
        this.readback =
            create_buffer(gpu, sizes[6], vk::BufferUsageFlags::TRANSFER_DST, HOST_READ)?;
        this.init_pipelines()?;
        Ok(this)
    }

    fn init_pipelines(&mut self) -> Result<(), GpuError> {
        let gpu = self.gpu.clone();
        let dev = &gpu.0.device;
        let storage = |binding: u32| {
            vk::DescriptorSetLayoutBinding::default()
                .binding(binding)
                .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
                .descriptor_count(1)
                .stage_flags(vk::ShaderStageFlags::COMPUTE)
        };
        let motion_bindings = [storage(0), storage(1), storage(2), storage(3), storage(4)];
        let halve_bindings = [
            vk::DescriptorSetLayoutBinding::default()
                .binding(0)
                .descriptor_type(vk::DescriptorType::STORAGE_IMAGE)
                .descriptor_count(1)
                .stage_flags(vk::ShaderStageFlags::COMPUTE),
            storage(1),
        ];
        // SAFETY: every created handle is stored in `self` right away, so
        // `Drop` destroys it on any later error; null handles are no-ops.
        unsafe {
            self.set_layout = dev.create_descriptor_set_layout(
                &vk::DescriptorSetLayoutCreateInfo::default().bindings(&motion_bindings),
                None,
            )?;
            self.halve_set_layout = dev.create_descriptor_set_layout(
                &vk::DescriptorSetLayoutCreateInfo::default().bindings(&halve_bindings),
                None,
            )?;
            let motion_push = [vk::PushConstantRange::default()
                .stage_flags(vk::ShaderStageFlags::COMPUTE)
                .size(32)];
            let halve_push = [vk::PushConstantRange::default()
                .stage_flags(vk::ShaderStageFlags::COMPUTE)
                .size(24)];
            self.pipeline_layout = dev.create_pipeline_layout(
                &vk::PipelineLayoutCreateInfo::default()
                    .set_layouts(std::slice::from_ref(&self.set_layout))
                    .push_constant_ranges(&motion_push),
                None,
            )?;
            self.halve_pipeline_layout = dev.create_pipeline_layout(
                &vk::PipelineLayoutCreateInfo::default()
                    .set_layouts(std::slice::from_ref(&self.halve_set_layout))
                    .push_constant_ranges(&halve_push),
                None,
            )?;
            self.pipeline = compute_pipeline(&gpu, MOTION_SPV, self.pipeline_layout)?;
            self.halve_pipeline = compute_pipeline(&gpu, HALVE_SPV, self.halve_pipeline_layout)?;
            let sizes = [
                vk::DescriptorPoolSize::default()
                    .ty(vk::DescriptorType::STORAGE_BUFFER)
                    .descriptor_count(6),
                vk::DescriptorPoolSize::default()
                    .ty(vk::DescriptorType::STORAGE_IMAGE)
                    .descriptor_count(1),
            ];
            self.pool = dev.create_descriptor_pool(
                &vk::DescriptorPoolCreateInfo::default()
                    .max_sets(2)
                    .pool_sizes(&sizes),
                None,
            )?;
            let set_layouts = [self.set_layout, self.halve_set_layout];
            let sets = dev.allocate_descriptor_sets(
                &vk::DescriptorSetAllocateInfo::default()
                    .descriptor_pool(self.pool)
                    .set_layouts(&set_layouts),
            )?;
            self.set = sets[0];
            self.halve_set = sets[1];
            let infos: Vec<[vk::DescriptorBufferInfo; 1]> =
                [&self.pix, &self.vecs, &self.blk, &self.sums, &self.params]
                    .iter()
                    .map(|b| {
                        [vk::DescriptorBufferInfo::default()
                            .buffer(b.buffer)
                            .range(vk::WHOLE_SIZE)]
                    })
                    .collect();
            let mut writes: Vec<vk::WriteDescriptorSet<'_>> = infos
                .iter()
                .enumerate()
                .map(|(binding, info)| {
                    vk::WriteDescriptorSet::default()
                        .dst_set(self.set)
                        .dst_binding(binding as u32)
                        .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
                        .buffer_info(info)
                })
                .collect();
            writes.push(
                vk::WriteDescriptorSet::default()
                    .dst_set(self.halve_set)
                    .dst_binding(1)
                    .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
                    .buffer_info(&infos[0]),
            );
            dev.update_descriptor_sets(&writes, &[]);
            self.cmd_pool = dev.create_command_pool(
                &vk::CommandPoolCreateInfo::default()
                    .queue_family_index(gpu.0.queue_family)
                    .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER),
                None,
            )?;
            self.cmd = dev.allocate_command_buffers(
                &vk::CommandBufferAllocateInfo::default()
                    .command_pool(self.cmd_pool)
                    .level(vk::CommandBufferLevel::PRIMARY)
                    .command_buffer_count(1),
            )?[0];
            self.fence = dev.create_fence(&vk::FenceCreateInfo::default(), None)?;
            if gpu.0.timestamp_valid_bits > 0 {
                self.timestamps = Some(
                    dev.create_query_pool(
                        &vk::QueryPoolCreateInfo::default()
                            .query_type(vk::QueryType::TIMESTAMP)
                            .query_count(2),
                        None,
                    )?,
                );
            }
        }
        Ok(())
    }

    /// Field shape this estimator produces.
    pub fn shape(&self) -> FieldShape {
        self.layout.shape
    }

    /// Forgets the previous frame (recentering, new stream revision): the
    /// next push only primes the estimator.
    pub fn reset(&mut self) {
        self.previous_q = None;
        self.current_q = None;
    }

    /// Uploads a new frame from CPU planes, one per eye, at input resolution.
    pub fn push_planes(
        &mut self,
        planes: &[PlaneRef<'_>],
        orientation: Quat,
    ) -> Result<(), GpuError> {
        self.wait_pending()?;
        let l = &self.layout;
        if planes.len() != l.eyes as usize
            || planes
                .iter()
                .any(|p| (p.width() as u32, p.height() as u32) != (l.lw[0], l.lh[0]))
        {
            return Err(GpuError::Invalid(
                "SSW estimator: planes do not match the eyes",
            ));
        }
        let slot = 1 - self.current_slot;
        let level0 = u64::from(l.lw[0]) * u64::from(l.lh[0]) * 4;
        let mut words = Vec::with_capacity((level0 / 4) as usize * planes.len());
        for p in planes {
            for y in 0..p.height() {
                for x in 0..p.width() {
                    words.push(u32::from(p.at(x, y)));
                }
            }
        }
        self.write_host(&self.staging, &words)?;
        let regions: Vec<vk::BufferCopy> = (0..planes.len())
            .map(|e| {
                vk::BufferCopy::default()
                    .src_offset(e as u64 * level0)
                    .dst_offset(u64::from(self.layout.raw[e][slot]) * 4)
                    .size(level0)
            })
            .collect();
        let dev = &self.gpu.0.device;
        let (pix, staging) = (self.pix.buffer, self.staging.buffer);
        self.submit(|cmd| {
            // SAFETY: recording into this estimator's command buffer.
            unsafe {
                dev.cmd_copy_buffer(cmd, staging, pix, &regions);
            }
        })?;
        self.advance(slot, orientation);
        Ok(())
    }

    /// Takes a new frame straight from the composited stream: `luma` is the
    /// R8 Y plane of the SBS NV12 surface, in `GENERAL` layout and last
    /// written by a compute shader on this queue. Each eye is halved with a
    /// 2×2 box, so the stream must be `4 × width` by `2 × height` for an
    /// estimator of two `width × height` eyes.
    pub fn push_sbs_luma(
        &mut self,
        luma: &ImportedDmaBufImage,
        orientation: Quat,
    ) -> Result<(), GpuError> {
        Self::check_r8(luma)?;
        self.push_sbs_view(luma.view, luma.width, luma.height, orientation)
    }

    fn check_r8(luma: &ImportedDmaBufImage) -> Result<(), GpuError> {
        if luma.format == vk::Format::R8_UNORM {
            Ok(())
        } else {
            Err(GpuError::Invalid("SSW estimator: SBS luma must be R8"))
        }
    }

    pub(crate) fn push_sbs_view(
        &mut self,
        view: vk::ImageView,
        width: u32,
        height: u32,
        orientation: Quat,
    ) -> Result<(), GpuError> {
        self.wait_pending()?;
        let halve = self.prepare_halve(view, width, height)?;
        let dev = &self.gpu.0.device;
        self.submit(|cmd| {
            // SAFETY: recording into this estimator's command buffer.
            unsafe { self.record_halve(dev, cmd, &halve) };
        })?;
        self.advance(halve.slot, orientation);
        Ok(())
    }

    /// The streaming path of the server (PR-6): takes the composited luma
    /// like [`Self::push_sbs_luma`] and, when a previous frame exists,
    /// estimates in the **same submission without waiting**, so the GPU
    /// works while the caller encodes. [`Self::collect`] returns the result.
    /// Returns whether an estimate is on its way. A result not collected
    /// before the next submission is discarded.
    pub fn submit_sbs_luma(
        &mut self,
        luma: &ImportedDmaBufImage,
        orientation: Quat,
        temporal: Option<&MotionField>,
    ) -> Result<bool, GpuError> {
        Self::check_r8(luma)?;
        self.submit_sbs_view(luma.view, luma.width, luma.height, orientation, temporal)
    }

    pub(crate) fn submit_sbs_view(
        &mut self,
        view: vk::ImageView,
        width: u32,
        height: u32,
        orientation: Quat,
        temporal: Option<&MotionField>,
    ) -> Result<bool, GpuError> {
        self.wait_pending()?;
        let halve = self.prepare_halve(view, width, height)?;
        let started = Instant::now();
        self.advance(halve.slot, orientation);
        let estimate = match self.prepare_estimate(temporal) {
            Ok(estimate) => estimate,
            Err(error) => {
                self.reset();
                return Err(error);
            }
        };
        let dev = &self.gpu.0.device;
        let submitted = self.submit_nowait(|cmd| {
            // SAFETY: recording into this estimator's command buffer.
            unsafe {
                self.record_halve(dev, cmd, &halve);
                if let Some(estimate) = &estimate {
                    self.record_estimate(dev, cmd, estimate);
                }
            }
        });
        if let Err(error) = submitted {
            self.reset();
            return Err(error);
        }
        let has_estimate = estimate.is_some();
        self.pending = Some(Pending {
            started,
            has_estimate,
        });
        Ok(has_estimate)
    }

    /// Waits for the submission of [`Self::submit_sbs_luma`] and returns its
    /// estimate; `None` when nothing was pending or it had no previous frame.
    pub fn collect(&mut self) -> Result<Option<(Estimate, GpuMotionTiming)>, GpuError> {
        let Some(pending) = self.pending else {
            return Ok(None);
        };
        self.wait_pending()?;
        if !pending.has_estimate {
            return Ok(None);
        }
        let mut result = self.read_estimate()?;
        result.1.wall_ns = u64::try_from(pending.started.elapsed().as_nanos()).unwrap_or(u64::MAX);
        Ok(Some(result))
    }

    /// Whether a [`Self::submit_sbs_luma`] has not been collected yet.
    pub const fn is_pending(&self) -> bool {
        self.pending.is_some()
    }

    fn prepare_halve(
        &mut self,
        view: vk::ImageView,
        width: u32,
        height: u32,
    ) -> Result<HalveRecord, GpuError> {
        let l = &self.layout;
        if l.eyes != 2 || width / 4 != l.lw[0] || height / 2 != l.lh[0] {
            return Err(GpuError::Invalid(
                "SSW estimator: SBS luma must be (4 × eye width) × (2 × eye height)",
            ));
        }
        let slot = 1 - self.current_slot;
        let record = HalveRecord {
            slot,
            push: [
                width / 2,
                l.lw[0],
                l.lh[0],
                2,
                l.raw[0][slot],
                l.raw[1][slot],
            ],
            groups: [l.lw[0].div_ceil(8), l.lh[0].div_ceil(8), 2],
        };
        let image_info = [vk::DescriptorImageInfo::default()
            .image_view(view)
            .image_layout(vk::ImageLayout::GENERAL)];
        // SAFETY: no submission is pending (callers wait first), so the
        // halve set is not in use.
        unsafe {
            self.gpu.0.device.update_descriptor_sets(
                &[vk::WriteDescriptorSet::default()
                    .dst_set(self.halve_set)
                    .dst_binding(0)
                    .descriptor_type(vk::DescriptorType::STORAGE_IMAGE)
                    .image_info(&image_info)],
                &[],
            );
        }
        Ok(record)
    }

    /// # Safety
    /// `cmd` must be this estimator's command buffer, recording.
    unsafe fn record_halve(&self, dev: &ash::Device, cmd: vk::CommandBuffer, halve: &HalveRecord) {
        let layout = self.halve_pipeline_layout;
        // SAFETY: guaranteed by the caller.
        unsafe {
            // The luma was written by the compositor's compute shader.
            memory_barrier(dev, cmd);
            dev.cmd_bind_pipeline(cmd, vk::PipelineBindPoint::COMPUTE, self.halve_pipeline);
            dev.cmd_bind_descriptor_sets(
                cmd,
                vk::PipelineBindPoint::COMPUTE,
                layout,
                0,
                &[self.halve_set],
                &[],
            );
            dev.cmd_push_constants(
                cmd,
                layout,
                vk::ShaderStageFlags::COMPUTE,
                0,
                words_as_bytes(&halve.push),
            );
            dev.cmd_dispatch(cmd, halve.groups[0], halve.groups[1], halve.groups[2]);
            memory_barrier(dev, cmd);
        }
    }

    fn advance(&mut self, slot: usize, orientation: Quat) {
        self.current_slot = slot;
        self.previous_q = self.current_q;
        self.current_q = Some(orientation);
    }

    /// Estimates the motion from the previous pushed frame to the newest.
    /// `None` until two frames were pushed since the last reset. `temporal`
    /// is the previous field (ignored unless it has this estimator's shape).
    pub fn estimate(
        &mut self,
        temporal: Option<&MotionField>,
    ) -> Result<Option<(Estimate, GpuMotionTiming)>, GpuError> {
        self.wait_pending()?;
        let started = Instant::now();
        let Some(estimate) = self.prepare_estimate(temporal)? else {
            return Ok(None);
        };
        let dev = &self.gpu.0.device;
        self.submit(|cmd| {
            // SAFETY: recording into this estimator's command buffer.
            unsafe { self.record_estimate(dev, cmd, &estimate) };
        })?;
        let mut result = self.read_estimate()?;
        result.1.wall_ns = u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX);
        Ok(Some(result))
    }

    /// Writes the parameters (and the temporal candidate) for an estimate of
    /// the two newest frames; `None` without a previous frame.
    fn prepare_estimate(
        &mut self,
        temporal: Option<&MotionField>,
    ) -> Result<Option<EstimateRecord>, GpuError> {
        let (Some(previous_q), Some(current_q)) = (self.previous_q, self.current_q) else {
            return Ok(None);
        };
        let layout = &self.layout;
        let rotation = (previous_q.conjugate() * current_q).matrix();
        let intrinsics: Vec<EyeIntrinsics> = self
            .intrinsics
            .iter()
            .map(|k| k.scaled_to(layout.lw[0] as usize, layout.lh[0] as usize))
            .collect();
        let params = pack_params(
            layout,
            &self.config,
            &intrinsics,
            rotation,
            self.current_slot,
        );
        self.write_host(&self.params, &params)?;
        let temporal = temporal.filter(|t| t.shape() == layout.shape);
        if let Some(t) = temporal {
            let words: Vec<u32> = (0..layout.eyes as usize)
                .flat_map(|e| temporal_qpel(t, e, &self.config))
                .flat_map(|v| [v[0] as u32, v[1] as u32])
                .collect();
            self.write_host(&self.staging, &words)?;
        }
        let (steps, final_slot) = vector_schedule(layout.levels, u32::from(self.config.passes));
        Ok(Some(EstimateRecord {
            steps,
            final_slot,
            has_temporal: temporal.is_some(),
        }))
    }

    /// # Safety
    /// `cmd` must be this estimator's command buffer, recording, and
    /// [`Self::prepare_estimate`] must have written this record's parameters.
    unsafe fn record_estimate(
        &self,
        dev: &ash::Device,
        cmd: vk::CommandBuffer,
        rec: &EstimateRecord,
    ) {
        let layout = &self.layout;
        let (pipeline, pipeline_layout, set) = (self.pipeline, self.pipeline_layout, self.set);
        let (vecs, blk, sums, staging, readback) = (
            self.vecs.buffer,
            self.blk.buffer,
            self.sums.buffer,
            self.staging.buffer,
            self.readback.buffer,
        );
        let timestamps = self.timestamps;
        let eyes = layout.eyes;
        let slot_bytes = 2 * u64::from(layout.blocks) * 8;
        let blocks_eyes = u64::from(layout.blocks) * u64::from(eyes);
        let temporal_slot = if rec.has_temporal {
            SLOT_TEMPORAL
        } else {
            NO_SLOT
        };
        // SAFETY: guaranteed by the caller; every buffer belongs to this
        // estimator and outlives the submission.
        unsafe {
            if let Some(pool) = timestamps {
                dev.cmd_reset_query_pool(cmd, pool, 0, 2);
            }
            dev.cmd_fill_buffer(cmd, vecs, layout.slot_byte_offset(SLOT_ZERO), slot_bytes, 0);
            if rec.has_temporal {
                dev.cmd_copy_buffer(
                    cmd,
                    staging,
                    vecs,
                    &[vk::BufferCopy::default()
                        .dst_offset(layout.slot_byte_offset(SLOT_TEMPORAL))
                        .size(blocks_eyes * 8)],
                );
            }
            memory_barrier(dev, cmd);
            if let Some(pool) = timestamps {
                dev.cmd_write_timestamp(cmd, vk::PipelineStageFlags::TOP_OF_PIPE, pool, 0);
            }
            dev.cmd_bind_pipeline(cmd, vk::PipelineBindPoint::COMPUTE, pipeline);
            dev.cmd_bind_descriptor_sets(
                cmd,
                vk::PipelineBindPoint::COMPUTE,
                pipeline_layout,
                0,
                &[set],
                &[],
            );
            let dispatch = |push: [u32; 8], groups: [u32; 3]| {
                dev.cmd_push_constants(
                    cmd,
                    pipeline_layout,
                    vk::ShaderStageFlags::COMPUTE,
                    0,
                    words_as_bytes(&push),
                );
                dev.cmd_dispatch(cmd, groups[0], groups[1], groups[2]);
                memory_barrier(dev, cmd);
            };
            let pixels = |l: usize| [layout.lw[l].div_ceil(8), layout.lh[l].div_ceil(8), eyes];
            let blocks = [layout.gw.div_ceil(8), layout.gh.div_ceil(8), eyes];
            let none = NO_SLOT;
            dispatch(
                [MODE_PREWARP, 0, 0, none, none, none, none, eyes],
                pixels(0),
            );
            dispatch(
                [MODE_ROWSUM, 0, 0, none, none, none, none, eyes],
                [1, layout.lh[0].div_ceil(8), eyes],
            );
            for l in 1..layout.levels {
                dispatch(
                    [MODE_DOWNSAMPLE, l, 0, none, none, none, none, eyes],
                    pixels(l as usize),
                );
            }
            for [mode, level, pass, src, dst, coarse] in &rec.steps {
                dispatch(
                    [
                        *mode,
                        *level,
                        *pass,
                        *src,
                        *dst,
                        *coarse,
                        temporal_slot,
                        eyes,
                    ],
                    blocks,
                );
            }
            dispatch(
                [
                    MODE_CONFIDENCE,
                    0,
                    0,
                    rec.final_slot,
                    none,
                    none,
                    none,
                    eyes,
                ],
                blocks,
            );
            dispatch(
                [
                    MODE_MEDIAN,
                    0,
                    0,
                    rec.final_slot,
                    SLOT_OUT,
                    none,
                    none,
                    eyes,
                ],
                blocks,
            );
            if let Some(pool) = timestamps {
                dev.cmd_write_timestamp(cmd, vk::PipelineStageFlags::BOTTOM_OF_PIPE, pool, 1);
            }
            let to_transfer = vk::MemoryBarrier::default()
                .src_access_mask(vk::AccessFlags::SHADER_WRITE)
                .dst_access_mask(vk::AccessFlags::TRANSFER_READ);
            dev.cmd_pipeline_barrier(
                cmd,
                vk::PipelineStageFlags::COMPUTE_SHADER,
                vk::PipelineStageFlags::TRANSFER,
                vk::DependencyFlags::empty(),
                &[to_transfer],
                &[],
                &[],
            );
            let vec_bytes = blocks_eyes * 8;
            let blk_bytes = blocks_eyes * 12;
            dev.cmd_copy_buffer(
                cmd,
                vecs,
                readback,
                &[vk::BufferCopy::default()
                    .src_offset(layout.slot_byte_offset(SLOT_OUT))
                    .size(vec_bytes)],
            );
            dev.cmd_copy_buffer(
                cmd,
                blk,
                readback,
                &[vk::BufferCopy::default()
                    .dst_offset(vec_bytes)
                    .size(blk_bytes)],
            );
            dev.cmd_copy_buffer(
                cmd,
                sums,
                readback,
                &[vk::BufferCopy::default()
                    .dst_offset(vec_bytes + blk_bytes)
                    .size(u64::from(layout.sums_words) * 4)],
            );
            let to_host = vk::MemoryBarrier::default()
                .src_access_mask(vk::AccessFlags::TRANSFER_WRITE)
                .dst_access_mask(vk::AccessFlags::HOST_READ);
            dev.cmd_pipeline_barrier(
                cmd,
                vk::PipelineStageFlags::TRANSFER,
                vk::PipelineStageFlags::HOST,
                vk::DependencyFlags::empty(),
                &[to_host],
                &[],
                &[],
            );
        }
    }

    /// Reads back a completed estimate (`wall_ns` is set by the caller).
    fn read_estimate(&self) -> Result<(Estimate, GpuMotionTiming), GpuError> {
        let gpu_ns = self.read_timestamps();
        let words = self.read_host(&self.readback)?;
        let raws = unpack_results(&self.layout, &words);
        let estimate = finish(self.layout.shape, &self.config, &raws);
        Ok((estimate, GpuMotionTiming { gpu_ns, wall_ns: 0 }))
    }

    fn read_timestamps(&self) -> Option<u64> {
        let pool = self.timestamps?;
        let mut stamps = [0u64; 2];
        // SAFETY: both queries were written by the completed submission.
        unsafe {
            self.gpu
                .0
                .device
                .get_query_pool_results(pool, 0, &mut stamps, vk::QueryResultFlags::TYPE_64)
                .ok()?;
        }
        let bits = self.gpu.0.timestamp_valid_bits.min(64);
        let mask = if bits == 64 {
            u64::MAX
        } else {
            (1u64 << bits) - 1
        };
        let ticks = stamps[1].wrapping_sub(stamps[0]) & mask;
        let ns = ticks as f64 * f64::from(self.gpu.0.timestamp_period);
        (ns.is_finite() && ns >= 0.0).then_some(ns as u64)
    }

    fn write_host(&self, buffer: &Buffer, words: &[u32]) -> Result<(), GpuError> {
        let bytes = std::mem::size_of_val(words) as u64;
        if bytes > buffer.size {
            return Err(GpuError::Invalid("SSW estimator: host write too large"));
        }
        let dev = &self.gpu.0.device;
        // SAFETY: host-visible coherent memory, not in use by the GPU (every
        // submission is waited for), mapped for exactly `bytes`.
        unsafe {
            let mapped =
                dev.map_memory(buffer.memory, 0, bytes.max(4), vk::MemoryMapFlags::empty())?;
            std::ptr::copy_nonoverlapping(words.as_ptr(), mapped.cast::<u32>(), words.len());
            dev.unmap_memory(buffer.memory);
        }
        Ok(())
    }

    fn read_host(&self, buffer: &Buffer) -> Result<Vec<u32>, GpuError> {
        let dev = &self.gpu.0.device;
        let len = (buffer.size / 4) as usize;
        // SAFETY: as in `write_host`; the transfer was made host-visible by
        // the final barrier and the fence wait.
        unsafe {
            let mapped =
                dev.map_memory(buffer.memory, 0, buffer.size, vk::MemoryMapFlags::empty())?;
            let words = std::slice::from_raw_parts(mapped.cast::<u32>(), len).to_vec();
            dev.unmap_memory(buffer.memory);
            Ok(words)
        }
    }

    /// Records `record` into the command buffer, submits it and waits.
    fn submit(&self, record: impl FnOnce(vk::CommandBuffer)) -> Result<(), GpuError> {
        self.submit_nowait(record)?;
        self.wait_fence()
    }

    /// Records and submits without waiting; the fence signals completion.
    /// The caller must have waited for any earlier submission.
    fn submit_nowait(&self, record: impl FnOnce(vk::CommandBuffer)) -> Result<(), GpuError> {
        let gpu = &self.gpu;
        let _queue = gpu
            .0
            .queue_lock
            .lock()
            .map_err(|_| GpuError::Invalid("queue lock poisoned"))?;
        let dev = &gpu.0.device;
        // SAFETY: the queue is serialized by `queue_lock`; the previous use
        // of the command buffer completed (callers wait for it first).
        unsafe {
            dev.reset_command_buffer(self.cmd, vk::CommandBufferResetFlags::empty())?;
            dev.begin_command_buffer(
                self.cmd,
                &vk::CommandBufferBeginInfo::default()
                    .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
            )?;
            record(self.cmd);
            dev.end_command_buffer(self.cmd)?;
            dev.reset_fences(&[self.fence])?;
            let cmds = [self.cmd];
            dev.queue_submit(
                gpu.0.queue,
                &[vk::SubmitInfo::default().command_buffers(&cmds)],
                self.fence,
            )?;
        }
        Ok(())
    }

    fn wait_fence(&self) -> Result<(), GpuError> {
        // SAFETY: the fence belongs to this estimator.
        unsafe {
            self.gpu
                .0
                .device
                .wait_for_fences(&[self.fence], true, 5_000_000_000)?;
        }
        Ok(())
    }

    /// Waits for an uncollected [`Self::submit_sbs_luma`].
    fn wait_pending(&mut self) -> Result<(), GpuError> {
        if self.pending.take().is_some() {
            if let Err(error) = self.wait_fence() {
                self.reset();
                return Err(error);
            }
        }
        Ok(())
    }
}

/// A recorded but unsubmitted halving.
struct HalveRecord {
    slot: usize,
    push: [u32; 6],
    groups: [u32; 3],
}

/// The stages of one estimate, with parameters already written.
struct EstimateRecord {
    steps: Vec<[u32; 6]>,
    final_slot: u32,
    has_temporal: bool,
}

/// An uncollected streaming submission.
#[derive(Clone, Copy)]
struct Pending {
    started: Instant,
    has_estimate: bool,
}

/// Splits the readback (`vectors | blocks | row sums`) into one [`EyeRaw`]
/// per eye, with the same arithmetic as the CPU reference.
fn unpack_results(layout: &Layout, words: &[u32]) -> Vec<EyeRaw> {
    let blocks = layout.blocks as usize;
    let eyes = layout.eyes as usize;
    let vec_words = blocks * eyes * 2;
    let blk_words = blocks * eyes * 3;
    let h = layout.lh[0] as usize;
    let pixels = f64::from(layout.lw[0]) * f64::from(layout.lh[0]);
    (0..eyes)
        .map(|e| {
            let vectors = (0..blocks)
                .map(|i| {
                    let at = (e * blocks + i) * 2;
                    [words[at] as i32, words[at + 1] as i32]
                })
                .collect();
            let block = |i: usize, k: usize| words[vec_words + (e * blocks + i) * 3 + k];
            let confidence = (0..blocks).map(|i| block(i, 0) as u8).collect();
            let residual: f64 = (0..blocks)
                .map(|i| f64::from(f32::from_bits(block(i, 1))))
                .sum();
            let texture: f64 = (0..blocks)
                .map(|i| f64::from(f32::from_bits(block(i, 2))))
                .sum();
            let sums = &words[vec_words + blk_words + e * 2 * h..][..2 * h];
            let cur: u64 = sums[..h].iter().map(|&v| u64::from(v)).sum();
            let warp: u64 = sums[h..].iter().map(|&v| u64::from(v)).sum();
            let mean = |s: u64| (s as f64 / pixels) as f32;
            EyeRaw {
                vectors,
                confidence,
                mean_residual: (residual / blocks as f64) as f32,
                mean_texture: (texture / blocks as f64) as f32,
                luma_delta: (mean(cur) - mean(warp)).abs(),
            }
        })
        .collect()
}

fn words_as_bytes(words: &[u32]) -> &[u8] {
    // SAFETY: u32 has no padding; the slice is valid for its byte length.
    unsafe { std::slice::from_raw_parts(words.as_ptr().cast::<u8>(), std::mem::size_of_val(words)) }
}

/// Orders every earlier shader/transfer write before later shader access.
///
/// # Safety
/// `cmd` must be in the recording state.
unsafe fn memory_barrier(dev: &ash::Device, cmd: vk::CommandBuffer) {
    let barrier = vk::MemoryBarrier::default()
        .src_access_mask(vk::AccessFlags::SHADER_WRITE | vk::AccessFlags::TRANSFER_WRITE)
        .dst_access_mask(vk::AccessFlags::SHADER_READ | vk::AccessFlags::SHADER_WRITE);
    // SAFETY: guaranteed by the caller.
    unsafe {
        dev.cmd_pipeline_barrier(
            cmd,
            vk::PipelineStageFlags::COMPUTE_SHADER | vk::PipelineStageFlags::TRANSFER,
            vk::PipelineStageFlags::COMPUTE_SHADER,
            vk::DependencyFlags::empty(),
            &[barrier],
            &[],
            &[],
        );
    }
}

fn compute_pipeline(
    gpu: &GpuDevice,
    spv: &[u8],
    layout: vk::PipelineLayout,
) -> Result<vk::Pipeline, GpuError> {
    let words = ash::util::read_spv(&mut Cursor::new(spv))
        .map_err(|_| GpuError::Invalid("SSW estimator: bad SPIR-V"))?;
    let dev = &gpu.0.device;
    // SAFETY: the module lives until the pipeline is created.
    unsafe {
        let module =
            dev.create_shader_module(&vk::ShaderModuleCreateInfo::default().code(&words), None)?;
        let info = vk::ComputePipelineCreateInfo::default()
            .stage(
                vk::PipelineShaderStageCreateInfo::default()
                    .stage(vk::ShaderStageFlags::COMPUTE)
                    .module(module)
                    .name(c"main"),
            )
            .layout(layout);
        let result = dev.create_compute_pipelines(vk::PipelineCache::null(), &[info], None);
        dev.destroy_shader_module(module, None);
        result.map(|p| p[0]).map_err(|(_, error)| error.into())
    }
}

impl Drop for GpuMotionEstimator {
    fn drop(&mut self) {
        if self.pending.take().is_some() {
            let _ = self.wait_fence();
        }
        let dev = &self.gpu.0.device;
        // SAFETY: every submission was waited for, so nothing is pending;
        // destroying null handles is a no-op.
        unsafe {
            if let Some(pool) = self.timestamps {
                dev.destroy_query_pool(pool, None);
            }
            dev.destroy_fence(self.fence, None);
            dev.destroy_command_pool(self.cmd_pool, None);
            dev.destroy_descriptor_pool(self.pool, None);
            dev.destroy_pipeline(self.pipeline, None);
            dev.destroy_pipeline(self.halve_pipeline, None);
            dev.destroy_pipeline_layout(self.pipeline_layout, None);
            dev.destroy_pipeline_layout(self.halve_pipeline_layout, None);
            dev.destroy_descriptor_set_layout(self.set_layout, None);
            dev.destroy_descriptor_set_layout(self.halve_set_layout, None);
            for b in [
                &self.pix,
                &self.vecs,
                &self.blk,
                &self.sums,
                &self.params,
                &self.staging,
                &self.readback,
            ] {
                dev.destroy_buffer(b.buffer, None);
                dev.free_memory(b.memory, None);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layout_places_every_plane_without_overlap() {
        let config = EstimatorConfig::default();
        let l = Layout::new(2, 100, 60, &config).unwrap();
        assert_eq!(l.lw, [100, 50, 25, 13]);
        assert_eq!(l.lh, [60, 30, 15, 8]);
        assert_eq!((l.gw, l.gh, l.block), (13, 8, 8));
        let mut spans: Vec<(u32, u32)> = Vec::new();
        for e in 0..2 {
            spans.push((l.raw[e][0], 6000));
            spans.push((l.raw[e][1], 6000));
            spans.push((l.valid[e], 6000));
            for lev in 0..3 {
                spans.push((l.warp[e][lev], l.lw[lev] * l.lh[lev]));
                if lev > 0 {
                    spans.push((l.cur[e][lev], l.lw[lev] * l.lh[lev]));
                }
            }
        }
        spans.sort_unstable();
        for pair in spans.windows(2) {
            assert!(pair[0].0 + pair[0].1 <= pair[1].0, "{pair:?}");
        }
        let last = spans.last().unwrap();
        assert_eq!(last.0 + last.1, l.pix_words);
        assert!(Layout::new(3, 100, 60, &config).is_err());
        let bad = EstimatorConfig {
            levels: 5,
            ..config
        };
        assert!(Layout::new(1, 100, 60, &bad).is_err());
    }

    #[test]
    fn params_match_the_shader_struct() {
        let config = EstimatorConfig::default();
        let l = Layout::new(2, 64, 48, &config).unwrap();
        let k = [
            EyeIntrinsics::symmetric(1.0, 64, 48),
            EyeIntrinsics::symmetric(0.8, 64, 48),
        ];
        let m = Quat::IDENTITY.matrix();
        let p = pack_params(&l, &config, &k, m, 1);
        assert_eq!(p.len(), PARAMS_WORDS);
        assert_eq!(&p[0..4], &l.lw);
        assert_eq!(p[8..12], [l.gw, l.gh, 8, 3]);
        // eye[1].tan_lrud starts after the 24 header words and eye[0] (28).
        assert_eq!(f32::from_bits(p[24 + 28 + 1]), 0.8);
        // eye[0].cur_off.x is the current raw slot; raw.x the previous one.
        assert_eq!(p[24 + 16], l.raw[0][1]);
        assert_eq!(p[24 + 24], l.raw[0][0]);
    }

    #[test]
    fn schedule_follows_the_cpu_level_loop() {
        let (steps, out) = vector_schedule(3, 2);
        let modes: Vec<(u32, u32, u32)> = steps.iter().map(|s| (s[0], s[1], s[2])).collect();
        assert_eq!(
            modes,
            [
                (MODE_EXHAUSTIVE, 2, 0),
                (MODE_PASS, 2, 0),
                (MODE_PASS, 2, 1),
                (MODE_PASS, 1, 0),
                (MODE_PASS, 1, 1),
                (MODE_PASS, 0, 0),
                (MODE_PASS, 0, 1),
                (MODE_REFINE, 0, 0),
            ]
        );
        // The top level reads the zero slot as its coarse field, each pass
        // reads what the previous step wrote, and no step writes what it reads.
        assert_eq!(steps[1][5], SLOT_ZERO);
        for pair in steps.windows(2) {
            assert_eq!(pair[1][3], pair[0][4]);
        }
        for s in &steps {
            assert!(s[4] != s[3] && s[4] != s[5] && SLOT_WORK.contains(&s[4]));
        }
        // Level 1 uses level 2's result as its coarse field throughout.
        assert_eq!(steps[3][5], steps[2][4]);
        assert_eq!(steps[4][5], steps[2][4]);
        assert_eq!(out, steps.last().unwrap()[4]);
    }
}

/// GPU tests: they compare the compute estimator with the CPU reference
/// (`Scan::Parallel`). Without a hardware Vulkan device they are skipped,
/// unless `SNAILXR_GPU_TEST_SOFTWARE=1` allows Mesa lavapipe.
#[cfg(test)]
mod gpu_tests {
    use super::*;
    use snail_ssw::testscene::{environment, textured, Scene};
    use snail_ssw::{estimate, EyeInput, Plane, Scan};

    fn gpu() -> Option<GpuDevice> {
        let software = std::env::var("SNAILXR_GPU_TEST_SOFTWARE").is_ok_and(|v| v == "1");
        match GpuDevice::create_compute_test(software) {
            Ok(gpu) => Some(gpu),
            Err(error) => {
                eprintln!(
                    "SKIP: no Vulkan device ({error}); SNAILXR_GPU_TEST_SOFTWARE=1 allows lavapipe"
                );
                None
            }
        }
    }

    fn config() -> EstimatorConfig {
        EstimatorConfig {
            scan: Scan::Parallel,
            ..EstimatorConfig::default()
        }
    }

    struct Case {
        name: &'static str,
        k: EyeIntrinsics,
        previous: Vec<Plane>,
        current: Vec<Plane>,
        q: [Quat; 2],
    }

    fn cases() -> Vec<Case> {
        let k = EyeIntrinsics::symmetric(1.0, 96, 80);
        let scene = Scene::object_over_background(96, 80);
        let q1 = Quat::from_axis_angle([0.0, 1.0, 0.0], 0.06)
            * Quat::from_axis_angle([1.0, 0.0, 0.0], -0.03);
        vec![
            Case {
                name: "translation",
                k,
                previous: vec![textured(96, 80, [0.0, 0.0], 11)],
                current: vec![textured(96, 80, [-3.5, 2.5], 11)],
                q: [Quat::IDENTITY; 2],
            },
            Case {
                name: "object, two eyes",
                k,
                previous: vec![scene.render(0.0), textured(96, 80, [0.0, 0.0], 5)],
                current: vec![scene.render(1.0), textured(96, 80, [4.0, 0.0], 5)],
                q: [Quat::IDENTITY; 2],
            },
            Case {
                name: "head rotation",
                k,
                previous: vec![environment(k, Quat::IDENTITY)],
                current: vec![environment(k, q1)],
                q: [Quat::IDENTITY, q1],
            },
            Case {
                name: "cut",
                k,
                previous: vec![textured(96, 80, [0.0, 0.0], 3)],
                current: vec![textured(96, 80, [0.0, 0.0], 555)],
                q: [Quat::IDENTITY; 2],
            },
        ]
    }

    fn views(planes: &[Plane]) -> Vec<PlaneRef<'_>> {
        planes.iter().map(Plane::view).collect()
    }

    fn cpu(case: &Case, temporal: Option<&MotionField>) -> Estimate {
        let eyes: Vec<EyeInput<'_>> = case
            .previous
            .iter()
            .zip(&case.current)
            .map(|(p, c)| EyeInput {
                previous: p.view(),
                current: c.view(),
                intrinsics: case.k,
            })
            .collect();
        estimate(&eyes, case.q[0], case.q[1], &config(), temporal).unwrap()
    }

    /// Fraction of blocks where both fields agree exactly.
    fn agreement(a: &MotionField, b: &MotionField) -> (f32, f32) {
        let n = a.vectors().len() as f32;
        let v = a
            .vectors()
            .iter()
            .zip(b.vectors())
            .filter(|(x, y)| x == y)
            .count();
        let c = a
            .confidence()
            .iter()
            .zip(b.confidence())
            .filter(|(x, y)| x == y)
            .count();
        (v as f32 / n, c as f32 / n)
    }

    fn assert_close(name: &str, gpu: &Estimate, cpu: &Estimate) {
        let (vectors, confidence) = agreement(&gpu.field, &cpu.field);
        eprintln!(
            "{name}: vectors {:.1}% confidence {:.1}% residual gpu {:.3} cpu {:.3} cut {}/{}",
            vectors * 100.0,
            confidence * 100.0,
            gpu.mean_residual,
            cpu.mean_residual,
            gpu.scene_cut,
            cpu.scene_cut
        );
        // Float contraction (fma) may flip exact ties; nothing else may differ.
        assert!(vectors >= 0.97, "{name}: vectors agree on {vectors}");
        assert!(
            confidence >= 0.97,
            "{name}: confidence agrees on {confidence}"
        );
        assert_eq!(gpu.scene_cut, cpu.scene_cut, "{name}");
        assert!(
            (gpu.mean_residual - cpu.mean_residual).abs() <= 0.02 * cpu.mean_residual + 0.05,
            "{name}"
        );
        assert!((gpu.mean_texture - cpu.mean_texture).abs() <= 0.01 * cpu.mean_texture + 0.01);
    }

    #[test]
    fn gpu_matches_the_cpu_reference() {
        let Some(gpu) = gpu() else { return };
        eprintln!("device: {}", gpu.name());
        for case in cases() {
            let eyes = vec![case.k; case.current.len()];
            let mut est = GpuMotionEstimator::new(&gpu, &eyes, config()).unwrap();
            assert!(est.estimate(None).unwrap().is_none(), "needs two frames");
            est.push_planes(&views(&case.previous), case.q[0]).unwrap();
            assert!(est.estimate(None).unwrap().is_none());
            est.push_planes(&views(&case.current), case.q[1]).unwrap();
            let (first, timing) = est.estimate(None).unwrap().unwrap();
            let reference = cpu(&case, None);
            assert_close(case.name, &first, &reference);
            eprintln!("  gpu {:?} ns, wall {} ns", timing.gpu_ns, timing.wall_ns);
            // The temporal candidate, fed the same field on both sides.
            let (second, _) = est.estimate(Some(&reference.field)).unwrap().unwrap();
            assert_close(case.name, &second, &cpu(&case, Some(&reference.field)));
            est.reset();
            assert!(est.estimate(None).unwrap().is_none());
        }
    }

    #[test]
    fn sbs_luma_input_equals_halved_planes() {
        let Some(gpu) = gpu() else { return };
        let (w, h) = (64usize, 48usize);
        let k = EyeIntrinsics::symmetric(1.0, w, h);
        // Full-resolution SBS frames: each eye 2w × 2h.
        let sbs = |shift: f32| {
            let eyes = [
                textured(2 * w, 2 * h, [shift, 0.0], 7),
                textured(2 * w, 2 * h, [0.0, shift], 9),
            ];
            let mut data = vec![0u8; 4 * w * 2 * h];
            for y in 0..2 * h {
                for (e, plane) in eyes.iter().enumerate() {
                    for x in 0..2 * w {
                        data[y * 4 * w + e * 2 * w + x] = plane.view().at(x, y);
                    }
                }
            }
            (data, eyes.map(|p| Plane::downsample(p.view())))
        };
        let Some(image) = R8Image::new(&gpu, (4 * w) as u32, (2 * h) as u32) else {
            eprintln!("SKIP: R8 storage images unsupported");
            return;
        };
        let mut from_image = GpuMotionEstimator::new(&gpu, &[k, k], config()).unwrap();
        let mut from_planes = GpuMotionEstimator::new(&gpu, &[k, k], config()).unwrap();
        for shift in [0.0, 3.0] {
            let (data, halved) = sbs(shift);
            image.upload(&data);
            from_image
                .push_sbs_view(image.view, image.width, image.height, Quat::IDENTITY)
                .unwrap();
            let views: Vec<_> = halved.iter().map(Plane::view).collect();
            from_planes.push_planes(&views, Quat::IDENTITY).unwrap();
        }
        let (a, _) = from_image.estimate(None).unwrap().unwrap();
        let (b, _) = from_planes.estimate(None).unwrap().unwrap();
        assert_eq!(a, b);
        // The streaming path (halve + estimate in one submission, collected
        // later) gives the same estimate.
        let mut streaming = GpuMotionEstimator::new(&gpu, &[k, k], config()).unwrap();
        for (i, shift) in [0.0, 3.0].into_iter().enumerate() {
            let (data, _) = sbs(shift);
            image.upload(&data);
            let estimating = streaming
                .submit_sbs_view(image.view, image.width, image.height, Quat::IDENTITY, None)
                .unwrap();
            assert_eq!(estimating, i == 1);
            assert!(streaming.is_pending());
            let collected = streaming.collect().unwrap();
            assert!(!streaming.is_pending());
            if i == 1 {
                assert_eq!(collected.unwrap().0, a);
            } else {
                assert!(collected.is_none());
            }
        }
        assert!(streaming.collect().unwrap().is_none());
        assert!(from_image
            .push_sbs_view(image.view, 100, 96, Quat::IDENTITY)
            .is_err());
    }

    /// `me_gpu_ms` at the Quest 3S stream size: two eyes of 800×896 (½ of
    /// 1600×1792). `cargo test -p snail-gpu --release -- --ignored me_gpu_time`
    #[test]
    #[ignore = "timing; run on the target GPU"]
    fn me_gpu_time_at_quest_size() {
        let Some(gpu) = gpu() else { return };
        let (w, h) = (800, 896);
        let k = EyeIntrinsics::symmetric(1.0, w, h);
        let mut est = GpuMotionEstimator::new(&gpu, &[k, k], EstimatorConfig::default()).unwrap();
        let mut times = Vec::new();
        for i in 0..12 {
            let frame = [
                textured(w, h, [i as f32 * 2.0, 0.0], 3),
                textured(w, h, [0.0, 0.0], 4),
            ];
            let views: Vec<_> = frame.iter().map(Plane::view).collect();
            est.push_planes(&views, Quat::IDENTITY).unwrap();
            let mut previous = None;
            if let Some((e, t)) = est.estimate(previous.as_ref()).unwrap() {
                times.push((t.gpu_ns, t.wall_ns));
                previous = Some(e.field);
            }
            let _ = previous;
        }
        eprintln!("device {}: (gpu ns, wall ns) {times:?}", gpu.name());
    }

    /// A plain R8 storage image in GENERAL layout, like the VA-API Y plane.
    struct R8Image {
        gpu: GpuDevice,
        image: vk::Image,
        memory: vk::DeviceMemory,
        view: vk::ImageView,
        width: u32,
        height: u32,
    }

    impl R8Image {
        fn new(gpu: &GpuDevice, width: u32, height: u32) -> Option<Self> {
            let dev = &gpu.0.device;
            // SAFETY: test-only objects owned by the returned value.
            unsafe {
                let props = gpu
                    .0
                    .instance
                    .get_physical_device_format_properties(gpu.0.physical, vk::Format::R8_UNORM);
                if !props
                    .optimal_tiling_features
                    .contains(vk::FormatFeatureFlags::STORAGE_IMAGE)
                {
                    return None;
                }
                let image = dev
                    .create_image(
                        &vk::ImageCreateInfo::default()
                            .image_type(vk::ImageType::TYPE_2D)
                            .format(vk::Format::R8_UNORM)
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
                                vk::ImageUsageFlags::STORAGE | vk::ImageUsageFlags::TRANSFER_DST,
                            ),
                        None,
                    )
                    .ok()?;
                let req = dev.get_image_memory_requirements(image);
                let kind = gpu
                    .memory_type(req.memory_type_bits, vk::MemoryPropertyFlags::empty())
                    .ok()?;
                let memory = dev
                    .allocate_memory(
                        &vk::MemoryAllocateInfo::default()
                            .allocation_size(req.size)
                            .memory_type_index(kind),
                        None,
                    )
                    .ok()?;
                dev.bind_image_memory(image, memory, 0).ok()?;
                let view = dev
                    .create_image_view(
                        &vk::ImageViewCreateInfo::default()
                            .image(image)
                            .view_type(vk::ImageViewType::TYPE_2D)
                            .format(vk::Format::R8_UNORM)
                            .subresource_range(
                                vk::ImageSubresourceRange::default()
                                    .aspect_mask(vk::ImageAspectFlags::COLOR)
                                    .level_count(1)
                                    .layer_count(1),
                            ),
                        None,
                    )
                    .ok()?;
                Some(Self {
                    gpu: gpu.clone(),
                    image,
                    memory,
                    view,
                    width,
                    height,
                })
            }
        }

        /// Copies `data` in and leaves the image in GENERAL layout.
        fn upload(&self, data: &[u8]) {
            let gpu = &self.gpu;
            let dev = &gpu.0.device;
            let staging = create_buffer(
                gpu,
                data.len() as u64,
                vk::BufferUsageFlags::TRANSFER_SRC,
                HOST,
            )
            .unwrap();
            let range = vk::ImageSubresourceRange::default()
                .aspect_mask(vk::ImageAspectFlags::COLOR)
                .level_count(1)
                .layer_count(1);
            // SAFETY: test-only one-shot submission, waited for below.
            unsafe {
                let mapped = dev
                    .map_memory(staging.memory, 0, staging.size, vk::MemoryMapFlags::empty())
                    .unwrap();
                std::ptr::copy_nonoverlapping(data.as_ptr(), mapped.cast::<u8>(), data.len());
                dev.unmap_memory(staging.memory);
                let pool = dev
                    .create_command_pool(
                        &vk::CommandPoolCreateInfo::default()
                            .queue_family_index(gpu.0.queue_family),
                        None,
                    )
                    .unwrap();
                let cmd = dev
                    .allocate_command_buffers(
                        &vk::CommandBufferAllocateInfo::default()
                            .command_pool(pool)
                            .level(vk::CommandBufferLevel::PRIMARY)
                            .command_buffer_count(1),
                    )
                    .unwrap()[0];
                dev.begin_command_buffer(cmd, &vk::CommandBufferBeginInfo::default())
                    .unwrap();
                let to_dst = vk::ImageMemoryBarrier::default()
                    .image(self.image)
                    .old_layout(vk::ImageLayout::UNDEFINED)
                    .new_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
                    .dst_access_mask(vk::AccessFlags::TRANSFER_WRITE)
                    .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                    .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                    .subresource_range(range);
                dev.cmd_pipeline_barrier(
                    cmd,
                    vk::PipelineStageFlags::TOP_OF_PIPE,
                    vk::PipelineStageFlags::TRANSFER,
                    vk::DependencyFlags::empty(),
                    &[],
                    &[],
                    &[to_dst],
                );
                dev.cmd_copy_buffer_to_image(
                    cmd,
                    staging.buffer,
                    self.image,
                    vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                    &[vk::BufferImageCopy::default()
                        .image_subresource(
                            vk::ImageSubresourceLayers::default()
                                .aspect_mask(vk::ImageAspectFlags::COLOR)
                                .layer_count(1),
                        )
                        .image_extent(vk::Extent3D {
                            width: self.width,
                            height: self.height,
                            depth: 1,
                        })],
                );
                let to_general = vk::ImageMemoryBarrier::default()
                    .image(self.image)
                    .old_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
                    .new_layout(vk::ImageLayout::GENERAL)
                    .src_access_mask(vk::AccessFlags::TRANSFER_WRITE)
                    .dst_access_mask(vk::AccessFlags::SHADER_READ)
                    .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                    .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                    .subresource_range(range);
                dev.cmd_pipeline_barrier(
                    cmd,
                    vk::PipelineStageFlags::TRANSFER,
                    vk::PipelineStageFlags::COMPUTE_SHADER,
                    vk::DependencyFlags::empty(),
                    &[],
                    &[],
                    &[to_general],
                );
                dev.end_command_buffer(cmd).unwrap();
                let fence = dev
                    .create_fence(&vk::FenceCreateInfo::default(), None)
                    .unwrap();
                {
                    let _queue = gpu.0.queue_lock.lock().unwrap();
                    dev.queue_submit(
                        gpu.0.queue,
                        &[vk::SubmitInfo::default().command_buffers(&[cmd])],
                        fence,
                    )
                    .unwrap();
                    dev.wait_for_fences(&[fence], true, 5_000_000_000).unwrap();
                }
                dev.destroy_fence(fence, None);
                dev.destroy_command_pool(pool, None);
                dev.destroy_buffer(staging.buffer, None);
                dev.free_memory(staging.memory, None);
            }
        }
    }

    impl Drop for R8Image {
        fn drop(&mut self) {
            let dev = &self.gpu.0.device;
            // SAFETY: no submission is pending (each one is waited for).
            unsafe {
                dev.destroy_image_view(self.view, None);
                dev.destroy_image(self.image, None);
                dev.free_memory(self.memory, None);
            }
        }
    }
}
