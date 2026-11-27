use std::sync::atomic::Ordering;
use std::sync::Arc;

use ash::vk;
use snail_core::{ClockDomain, FrameId, TimestampNs};

use crate::device::{rgba_bytes, GpuDevice, GpuError, GpuImage};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SubmitResult {
    Submitted,
    WouldBlock,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct CaptureReport {
    pub submitted: u64,
    pub completed: u64,
    pub consumed: u64,
    pub capacity_drops: u64,
    pub readback_bytes: u64,
}

pub struct CapturedEye {
    pub frame_id: FrameId,
    pub source_time: TimestampNs,
    pub eye: u32,
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

struct Work {
    source: Arc<GpuImage>,
    frame_id: FrameId,
    source_time: TimestampNs,
    eye: u32,
    complete: bool,
}

struct Slot {
    device: GpuDevice,
    destination: Arc<GpuImage>,
    buffer: vk::Buffer,
    memory: vk::DeviceMemory,
    fence: vk::Fence,
    command: vk::CommandBuffer,
    initialized: bool,
    work: Option<Work>,
}
impl Slot {
    fn new(
        device: &GpuDevice,
        width: u32,
        height: u32,
        pool: vk::CommandPool,
    ) -> Result<Self, GpuError> {
        let destination = device.create_rgba_image(width, height, 1)?;
        let mut slot = Self {
            device: device.clone(),
            destination,
            buffer: vk::Buffer::null(),
            memory: vk::DeviceMemory::null(),
            fence: vk::Fence::null(),
            command: vk::CommandBuffer::null(),
            initialized: false,
            work: None,
        };
        // SAFETY: all objects are owned here; partial errors run Slot::drop.
        unsafe {
            slot.buffer = device.0.device.create_buffer(
                &vk::BufferCreateInfo::default()
                    .size(slot.destination.storage_bytes() as u64)
                    .usage(vk::BufferUsageFlags::TRANSFER_DST)
                    .sharing_mode(vk::SharingMode::EXCLUSIVE),
                None,
            )?;
            let requirements = device.0.device.get_buffer_memory_requirements(slot.buffer);
            let kind = device.memory_type(
                requirements.memory_type_bits,
                vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT,
            )?;
            slot.memory = device.0.device.allocate_memory(
                &vk::MemoryAllocateInfo::default()
                    .allocation_size(requirements.size)
                    .memory_type_index(kind),
                None,
            )?;
            device
                .0
                .device
                .bind_buffer_memory(slot.buffer, slot.memory, 0)?;
            slot.fence = device
                .0
                .device
                .create_fence(&vk::FenceCreateInfo::default(), None)?;
            slot.command = device.0.device.allocate_command_buffers(
                &vk::CommandBufferAllocateInfo::default()
                    .command_pool(pool)
                    .level(vk::CommandBufferLevel::PRIMARY)
                    .command_buffer_count(1),
            )?[0];
        }
        Ok(slot)
    }
}
impl Drop for Slot {
    fn drop(&mut self) {
        // SAFETY: CapturePool quiesces jobs before dropping slots; initial
        // construction failures have not submitted any work. Null handles are
        // legal destroy/free no-ops. Command buffer is owned by the pool.
        unsafe {
            self.device.0.device.destroy_fence(self.fence, None);
            self.device.0.device.destroy_buffer(self.buffer, None);
            self.device.0.device.free_memory(self.memory, None);
        }
    }
}

/// Two independently owned GPU copy/readback slots, with one explicit fence each.
/// Submission/polling are nonblocking; readback is a separate lab consumer step.
pub struct CapturePool {
    device: GpuDevice,
    command_pool: vk::CommandPool,
    slots: [Slot; 2],
    report: CaptureReport,
}
impl CapturePool {
    pub fn new(device: &GpuDevice, width: u32, height: u32) -> Result<Self, GpuError> {
        rgba_bytes(width, height, 1)?;
        // SAFETY: initialization allocates an owned resettable graphics command pool.
        let pool = unsafe {
            device.0.device.create_command_pool(
                &vk::CommandPoolCreateInfo::default()
                    .queue_family_index(device.0.queue_family)
                    .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER),
                None,
            )
        }?;
        let slots = (|| {
            Ok::<_, GpuError>([
                Slot::new(device, width, height, pool)?,
                Slot::new(device, width, height, pool)?,
            ])
        })();
        match slots {
            Ok(slots) => Ok(Self {
                device: device.clone(),
                command_pool: pool,
                slots,
                report: CaptureReport::default(),
            }),
            Err(error) => {
                // SAFETY: failed construction has never submitted command buffers.
                unsafe {
                    device.0.device.destroy_command_pool(pool, None);
                }
                Err(error)
            }
        }
    }

    pub fn available(&self) -> usize {
        self.slots.iter().filter(|slot| slot.work.is_none()).count()
    }
    pub fn report(&self) -> CaptureReport {
        self.report
    }

    fn validate(
        &self,
        source: &Arc<GpuImage>,
        layer: u32,
        eye: u32,
        frame_id: FrameId,
        source_time: TimestampNs,
    ) -> Result<(), GpuError> {
        if frame_id.get() == 0
            || source_time.domain() != ClockDomain::Pc
            || eye > 1
            || layer >= source.layers
            || source.initialized.load(Ordering::Acquire) != 2
            || !Arc::ptr_eq(&source.device.0, &self.device.0)
            || source.width != self.slots[0].destination.width
            || source.height != self.slots[0].destination.height
        {
            return Err(GpuError::Invalid("unsupported capture source/identity"));
        }
        Ok(())
    }

    pub fn submit(
        &mut self,
        source: Arc<GpuImage>,
        layer: u32,
        eye: u32,
        frame_id: FrameId,
        source_time: TimestampNs,
    ) -> Result<SubmitResult, GpuError> {
        self.validate(&source, layer, eye, frame_id, source_time)?;
        let device = self.device.clone();
        let Ok(_guard) = device.0.queue_lock.try_lock() else {
            self.report.capacity_drops = self.report.capacity_drops.saturating_add(1);
            return Ok(SubmitResult::WouldBlock);
        };
        self.enqueue(source, layer, eye, frame_id, source_time)
    }

    /// Admission is all-or-nothing for the stereo pair: both slots and the queue
    /// are reserved before either copy. A native submission error is fatal, not
    /// a recoverable half-frame; consumers must reject incomplete pairs.
    pub fn submit_stereo(
        &mut self,
        sources: [(Arc<GpuImage>, u32); 2],
        frame_id: FrameId,
        source_time: TimestampNs,
    ) -> Result<SubmitResult, GpuError> {
        for (eye, (source, layer)) in sources.iter().enumerate() {
            self.validate(source, *layer, eye as u32, frame_id, source_time)?;
        }
        if self.available() < 2 {
            self.report.capacity_drops = self.report.capacity_drops.saturating_add(1);
            return Ok(SubmitResult::WouldBlock);
        }
        let device = self.device.clone();
        let Ok(_guard) = device.0.queue_lock.try_lock() else {
            self.report.capacity_drops = self.report.capacity_drops.saturating_add(1);
            return Ok(SubmitResult::WouldBlock);
        };
        for (eye, (source, layer)) in sources.into_iter().enumerate() {
            if self.enqueue(source, layer, eye as u32, frame_id, source_time)?
                != SubmitResult::Submitted
            {
                return Err(GpuError::Invalid("reserved stereo capacity disappeared"));
            }
        }
        Ok(SubmitResult::Submitted)
    }

    // Caller holds this device's queue guard; this function never re-locks it.
    fn enqueue(
        &mut self,
        source: Arc<GpuImage>,
        layer: u32,
        eye: u32,
        frame_id: FrameId,
        source_time: TimestampNs,
    ) -> Result<SubmitResult, GpuError> {
        let Some(slot) = self.slots.iter_mut().find(|slot| slot.work.is_none()) else {
            self.report.capacity_drops = self.report.capacity_drops.saturating_add(1);
            return Ok(SubmitResult::WouldBlock);
        };
        // SAFETY: source is caller/runtime-owned and initialized in COLOR_ATTACHMENT
        // layout; the caller serializes producer work on this same queue. Pool
        // owns free command/fence/destination/buffer. Barriers restore source
        // ownership/layout and order the readback before HOST reads.
        unsafe {
            let gpu = &self.device.0.device;
            gpu.reset_fences(&[slot.fence])?;
            gpu.reset_command_buffer(slot.command, vk::CommandBufferResetFlags::empty())?;
            gpu.begin_command_buffer(
                slot.command,
                &vk::CommandBufferBeginInfo::default()
                    .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
            )?;
            let source_range = vk::ImageSubresourceRange::default()
                .aspect_mask(vk::ImageAspectFlags::COLOR)
                .level_count(1)
                .base_array_layer(layer)
                .layer_count(1);
            let destination_range = source_range.base_array_layer(0);
            let src = vk::ImageMemoryBarrier::default()
                .image(source.image)
                .subresource_range(source_range)
                .old_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)
                .new_layout(vk::ImageLayout::TRANSFER_SRC_OPTIMAL)
                .src_access_mask(vk::AccessFlags::MEMORY_WRITE)
                .dst_access_mask(vk::AccessFlags::TRANSFER_READ)
                .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED);
            let dst = vk::ImageMemoryBarrier::default()
                .image(slot.destination.image)
                .subresource_range(destination_range)
                .old_layout(if slot.initialized {
                    vk::ImageLayout::TRANSFER_SRC_OPTIMAL
                } else {
                    vk::ImageLayout::UNDEFINED
                })
                .new_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
                .src_access_mask(if slot.initialized {
                    vk::AccessFlags::TRANSFER_READ
                } else {
                    vk::AccessFlags::empty()
                })
                .dst_access_mask(vk::AccessFlags::TRANSFER_WRITE)
                .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED);
            gpu.cmd_pipeline_barrier(
                slot.command,
                vk::PipelineStageFlags::ALL_COMMANDS,
                vk::PipelineStageFlags::TRANSFER,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                &[src, dst],
            );
            let region = vk::ImageCopy::default()
                .src_subresource(
                    vk::ImageSubresourceLayers::default()
                        .aspect_mask(vk::ImageAspectFlags::COLOR)
                        .mip_level(0)
                        .base_array_layer(layer)
                        .layer_count(1),
                )
                .dst_subresource(
                    vk::ImageSubresourceLayers::default()
                        .aspect_mask(vk::ImageAspectFlags::COLOR)
                        .mip_level(0)
                        .base_array_layer(0)
                        .layer_count(1),
                )
                .extent(vk::Extent3D {
                    width: source.width,
                    height: source.height,
                    depth: 1,
                });
            gpu.cmd_copy_image(
                slot.command,
                source.image,
                vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                slot.destination.image,
                vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                &[region],
            );
            let src = src
                .old_layout(vk::ImageLayout::TRANSFER_SRC_OPTIMAL)
                .new_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)
                .src_access_mask(vk::AccessFlags::TRANSFER_READ)
                .dst_access_mask(
                    vk::AccessFlags::COLOR_ATTACHMENT_READ
                        | vk::AccessFlags::COLOR_ATTACHMENT_WRITE,
                );
            let dst = dst
                .old_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
                .new_layout(vk::ImageLayout::TRANSFER_SRC_OPTIMAL)
                .src_access_mask(vk::AccessFlags::TRANSFER_WRITE)
                .dst_access_mask(vk::AccessFlags::TRANSFER_READ);
            gpu.cmd_pipeline_barrier(
                slot.command,
                vk::PipelineStageFlags::TRANSFER,
                vk::PipelineStageFlags::TRANSFER | vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                &[src, dst],
            );
            let region = vk::BufferImageCopy::default()
                .image_subresource(
                    vk::ImageSubresourceLayers::default()
                        .aspect_mask(vk::ImageAspectFlags::COLOR)
                        .layer_count(1),
                )
                .image_extent(vk::Extent3D {
                    width: source.width,
                    height: source.height,
                    depth: 1,
                });
            gpu.cmd_copy_image_to_buffer(
                slot.command,
                slot.destination.image,
                vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                slot.buffer,
                &[region],
            );
            let barrier = vk::BufferMemoryBarrier::default()
                .buffer(slot.buffer)
                .size(vk::WHOLE_SIZE)
                .src_access_mask(vk::AccessFlags::TRANSFER_WRITE)
                .dst_access_mask(vk::AccessFlags::HOST_READ)
                .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED);
            gpu.cmd_pipeline_barrier(
                slot.command,
                vk::PipelineStageFlags::TRANSFER,
                vk::PipelineStageFlags::HOST,
                vk::DependencyFlags::empty(),
                &[],
                &[barrier],
                &[],
            );
            gpu.end_command_buffer(slot.command)?;
            let commands = [slot.command];
            gpu.queue_submit(
                self.device.0.queue,
                &[vk::SubmitInfo::default().command_buffers(&commands)],
                slot.fence,
            )?;
        }
        slot.initialized = true;
        slot.work = Some(Work {
            source,
            frame_id,
            source_time,
            eye,
            complete: false,
        });
        self.report.submitted = self.report.submitted.saturating_add(1);
        Ok(SubmitResult::Submitted)
    }

    pub fn poll(&mut self) -> Result<(), GpuError> {
        for slot in &mut self.slots {
            if let Some(work) = &mut slot.work {
                // SAFETY: fence belongs to this live submitted slot; status is nonblocking.
                if !work.complete && unsafe { self.device.0.device.get_fence_status(slot.fence) }? {
                    work.complete = true;
                    self.report.completed = self.report.completed.saturating_add(1);
                }
            }
        }
        Ok(())
    }

    pub fn source_busy(&mut self, source: &Arc<GpuImage>) -> Result<bool, GpuError> {
        self.poll()?;
        Ok(self.slots.iter().any(|slot| {
            slot.work
                .as_ref()
                .is_some_and(|work| !work.complete && Arc::ptr_eq(&work.source, source))
        }))
    }

    /// Copies an already completed bounded readback into a consumer-owned vector.
    /// Never call this allocation/mapping step from the XR frame path.
    pub fn try_take(&mut self) -> Result<Option<CapturedEye>, GpuError> {
        self.poll()?;
        let Some(slot) = self
            .slots
            .iter_mut()
            .find(|slot| slot.work.as_ref().is_some_and(|work| work.complete))
        else {
            return Ok(None);
        };
        let bytes = slot.destination.storage_bytes();
        // SAFETY: fence completion + HOST barrier precede this coherent mapping;
        // allocation is at least bytes, pointer remains valid until unmap, and
        // no further writes are submitted until the work is consumed.
        let rgba = unsafe {
            let pointer = self.device.0.device.map_memory(
                slot.memory,
                0,
                bytes as u64,
                vk::MemoryMapFlags::empty(),
            )?;
            let value = std::slice::from_raw_parts(pointer.cast::<u8>(), bytes).to_vec();
            self.device.0.device.unmap_memory(slot.memory);
            value
        };
        let work = slot
            .work
            .take()
            .ok_or(GpuError::Invalid("capture work disappeared"))?;
        self.report.consumed = self.report.consumed.saturating_add(1);
        self.report.readback_bytes = self.report.readback_bytes.saturating_add(bytes as u64);
        Ok(Some(CapturedEye {
            frame_id: work.frame_id,
            source_time: work.source_time,
            eye: work.eye,
            width: slot.destination.width,
            height: slot.destination.height,
            rgba,
        }))
    }
}
impl Drop for CapturePool {
    fn drop(&mut self) {
        // SAFETY: only teardown waits. Jobs retain source images until quiescence;
        // pool is not used concurrently. Native driver hangs are not bounded by
        // our CPU admission rules and require a later recovery qualification.
        unsafe {
            if self.slots.iter().any(|slot| slot.work.is_some()) {
                let _ = self.device.0.device.device_wait_idle();
            }
            self.device
                .0
                .device
                .destroy_command_pool(self.command_pool, None);
        }
    }
}
