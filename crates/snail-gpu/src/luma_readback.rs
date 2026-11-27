//! Bounded, synchronous readback of the composited NV12 **luma** plane, for
//! diagnostic recorders (`snail-server --ssw-record`, SSW plan PR-4).
//!
//! It runs after the frame was composited and encoded: the Y plane of that
//! VA-API surface is idle in `GENERAL` layout and the encoder only reads it,
//! so copying it out never races the stream. The copy waits on its own
//! fence; nothing here is used unless a recording is active.

use ash::vk;

use crate::device::{GpuDevice, GpuError};
use crate::dmabuf::ImportedDmaBufImage;

/// One host-visible staging buffer sized for a `width × height` R8 plane.
pub(crate) struct LumaReadback {
    gpu: GpuDevice,
    width: u32,
    height: u32,
    buffer: vk::Buffer,
    memory: vk::DeviceMemory,
    pool: vk::CommandPool,
    cmd: vk::CommandBuffer,
    fence: vk::Fence,
}

impl LumaReadback {
    pub(crate) fn new(gpu: &GpuDevice, width: u32, height: u32) -> Result<Self, GpuError> {
        if width == 0 || height == 0 {
            return Err(GpuError::Invalid("luma readback extent must be nonzero"));
        }
        let bytes = u64::from(width) * u64::from(height);
        let dev = &gpu.0.device;
        let mut out = Self {
            gpu: gpu.clone(),
            width,
            height,
            buffer: vk::Buffer::null(),
            memory: vk::DeviceMemory::null(),
            pool: vk::CommandPool::null(),
            cmd: vk::CommandBuffer::null(),
            fence: vk::Fence::null(),
        };
        // SAFETY: every handle is owned by `out`; a partial failure drops it,
        // and destroying null handles is a no-op.
        unsafe {
            out.buffer = dev.create_buffer(
                &vk::BufferCreateInfo::default()
                    .size(bytes)
                    .usage(vk::BufferUsageFlags::TRANSFER_DST)
                    .sharing_mode(vk::SharingMode::EXCLUSIVE),
                None,
            )?;
            let requirements = dev.get_buffer_memory_requirements(out.buffer);
            let coherent =
                vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT;
            // Cached memory makes the CPU read ~10× faster on discrete GPUs.
            let kind = gpu
                .memory_type(
                    requirements.memory_type_bits,
                    coherent | vk::MemoryPropertyFlags::HOST_CACHED,
                )
                .or_else(|_| gpu.memory_type(requirements.memory_type_bits, coherent))?;
            out.memory = dev.allocate_memory(
                &vk::MemoryAllocateInfo::default()
                    .allocation_size(requirements.size)
                    .memory_type_index(kind),
                None,
            )?;
            dev.bind_buffer_memory(out.buffer, out.memory, 0)?;
            out.pool = dev.create_command_pool(
                &vk::CommandPoolCreateInfo::default()
                    .queue_family_index(gpu.0.queue_family)
                    .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER),
                None,
            )?;
            out.cmd = dev.allocate_command_buffers(
                &vk::CommandBufferAllocateInfo::default()
                    .command_pool(out.pool)
                    .level(vk::CommandBufferLevel::PRIMARY)
                    .command_buffer_count(1),
            )?[0];
            out.fence = dev.create_fence(&vk::FenceCreateInfo::default(), None)?;
        }
        Ok(out)
    }

    pub(crate) const fn extent(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    /// Copies `plane` (an R8 image in `GENERAL` layout, last written by a
    /// compute shader) into `out` as tightly packed rows.
    pub(crate) fn read(
        &mut self,
        plane: &ImportedDmaBufImage,
        out: &mut Vec<u8>,
    ) -> Result<(), GpuError> {
        if (plane.width, plane.height) != (self.width, self.height)
            || plane.format != vk::Format::R8_UNORM
        {
            return Err(GpuError::Invalid("luma readback plane mismatch"));
        }
        let len = self.width as usize * self.height as usize;
        let _queue = self
            .gpu
            .0
            .queue_lock
            .lock()
            .map_err(|_| GpuError::Invalid("queue lock poisoned"))?;
        let dev = &self.gpu.0.device;
        let sub = vk::ImageSubresourceRange::default()
            .aspect_mask(vk::ImageAspectFlags::COLOR)
            .level_count(1)
            .layer_count(1);
        // SAFETY: the queue is serialized by `queue_lock`; the image and the
        // buffer outlive the fence wait below; the mapping covers `len` bytes.
        unsafe {
            dev.reset_command_buffer(self.cmd, vk::CommandBufferResetFlags::empty())?;
            dev.begin_command_buffer(
                self.cmd,
                &vk::CommandBufferBeginInfo::default()
                    .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
            )?;
            // The compositor's writes were submitted earlier on this queue.
            let before = vk::ImageMemoryBarrier::default()
                .image(plane.image)
                .old_layout(vk::ImageLayout::GENERAL)
                .new_layout(vk::ImageLayout::GENERAL)
                .src_access_mask(vk::AccessFlags::SHADER_WRITE)
                .dst_access_mask(vk::AccessFlags::TRANSFER_READ)
                .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .subresource_range(sub);
            dev.cmd_pipeline_barrier(
                self.cmd,
                vk::PipelineStageFlags::COMPUTE_SHADER,
                vk::PipelineStageFlags::TRANSFER,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                &[before],
            );
            dev.cmd_copy_image_to_buffer(
                self.cmd,
                plane.image,
                vk::ImageLayout::GENERAL,
                self.buffer,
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
            let after = vk::BufferMemoryBarrier::default()
                .buffer(self.buffer)
                .size(vk::WHOLE_SIZE)
                .src_access_mask(vk::AccessFlags::TRANSFER_WRITE)
                .dst_access_mask(vk::AccessFlags::HOST_READ)
                .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED);
            dev.cmd_pipeline_barrier(
                self.cmd,
                vk::PipelineStageFlags::TRANSFER,
                vk::PipelineStageFlags::HOST,
                vk::DependencyFlags::empty(),
                &[],
                &[after],
                &[],
            );
            dev.end_command_buffer(self.cmd)?;
            dev.reset_fences(&[self.fence])?;
            let cmds = [self.cmd];
            dev.queue_submit(
                self.gpu.0.queue,
                &[vk::SubmitInfo::default().command_buffers(&cmds)],
                self.fence,
            )?;
            dev.wait_for_fences(&[self.fence], true, 2_000_000_000)?;
            let mapped = dev.map_memory(self.memory, 0, len as u64, vk::MemoryMapFlags::empty())?;
            out.clear();
            out.extend_from_slice(std::slice::from_raw_parts(mapped.cast::<u8>(), len));
            dev.unmap_memory(self.memory);
        }
        Ok(())
    }
}

impl Drop for LumaReadback {
    fn drop(&mut self) {
        // SAFETY: `read` waits for its fence before returning, so no command
        // buffer referencing these objects is pending. Null handles are no-ops.
        unsafe {
            let dev = &self.gpu.0.device;
            dev.destroy_fence(self.fence, None);
            dev.destroy_command_pool(self.pool, None);
            dev.destroy_buffer(self.buffer, None);
            dev.free_memory(self.memory, None);
        }
    }
}
