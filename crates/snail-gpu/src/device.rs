use std::ffi::{CStr, CString};
use std::fmt;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex};

use ash::{vk, Entry};

use crate::MAX_RGBA_BYTES;

#[derive(Debug)]
pub enum GpuError {
    Invalid(&'static str),
    Vulkan(vk::Result),
    Loader(String),
}
impl fmt::Display for GpuError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Invalid(message) => f.write_str(message),
            Self::Vulkan(result) => write!(f, "Vulkan: {result:?}"),
            Self::Loader(message) => write!(f, "Vulkan loader: {message}"),
        }
    }
}
impl std::error::Error for GpuError {}
impl From<vk::Result> for GpuError {
    fn from(value: vk::Result) -> Self {
        Self::Vulkan(value)
    }
}

pub(crate) struct DeviceInner {
    pub _entry: Entry,
    pub instance: ash::Instance,
    pub physical: vk::PhysicalDevice,
    pub device: ash::Device,
    pub queue: vk::Queue,
    pub queue_family: u32,
    pub queue_lock: Mutex<()>,
    pub timestamp_period: f32,
    pub timestamp_valid_bits: u32,
    pub vendor_id: u32,
    #[cfg_attr(not(snail_has_nvenc), allow(dead_code))]
    pub device_uuid: [u8; 16],
    pub buffer_copy_row_pitch_alignment: u64,
    pub has_queue_family_foreign: bool,
    memory: vk::PhysicalDeviceMemoryProperties,
    name: String,
    owns_device: bool,
}
impl Drop for DeviceInner {
    fn drop(&mut self) {
        if self.owns_device {
            // SAFETY: this owner destroys only its own device/instance, after
            // all Arc-owned images and jobs are gone. GPU quiescence is teardown,
            // not a frame callback; a hung native driver is not a bounded guarantee.
            unsafe {
                let _ = self.device.device_wait_idle();
                self.device.destroy_device(None);
                self.instance.destroy_instance(None);
            }
        }
    }
}

#[derive(Clone)]
pub struct GpuDevice(pub(crate) Arc<DeviceInner>);

impl GpuDevice {
    /// Creates a hardware Vulkan context for an explicitly requested local lab.
    /// Software/CPU Vulkan devices are rejected, never silently substituted.
    pub fn create_lab() -> Result<Self, GpuError> {
        Self::create_lab_with_extensions(&[])
    }

    /// Creates a hardware Vulkan 1.1 context with Linux DMA-BUF external memory and
    /// sync_fd external semaphore extensions enabled for zero-copy IPC.
    pub fn create_external() -> Result<Self, GpuError> {
        let exts = [
            ash::khr::external_memory_fd::NAME.as_ptr(),
            ash::ext::external_memory_dma_buf::NAME.as_ptr(),
            ash::ext::image_drm_format_modifier::NAME.as_ptr(),
            ash::khr::external_semaphore_fd::NAME.as_ptr(),
        ];
        Self::create_lab_with_extensions(&exts)
    }

    /// Compute-only context for GPU tests that compare with a CPU reference.
    /// A hardware device is preferred; a software one (Mesa lavapipe) is
    /// used only when `allow_software` is true, which callers set from an
    /// explicit opt-in (`SNAILXR_GPU_TEST_SOFTWARE=1`), never by default.
    pub fn create_compute_test(allow_software: bool) -> Result<Self, GpuError> {
        Self::create_with(&[], allow_software)
    }

    fn create_lab_with_extensions(
        device_extensions: &[*const std::ffi::c_char],
    ) -> Result<Self, GpuError> {
        Self::create_with(device_extensions, false)
    }

    fn create_with(
        device_extensions: &[*const std::ffi::c_char],
        allow_software: bool,
    ) -> Result<Self, GpuError> {
        // SAFETY: loading the standard Vulkan loader performs no instance call;
        // Entry keeps its dynamic library alive with the resulting context.
        let entry =
            unsafe { Entry::load() }.map_err(|error| GpuError::Loader(error.to_string()))?;
        let name =
            CString::new("SnailXR GPU lab").map_err(|_| GpuError::Invalid("application name"))?;
        let app = vk::ApplicationInfo::default()
            .application_name(&name)
            .api_version(vk::API_VERSION_1_1);
        // SAFETY: initialized instance info has no dangling extension pointers.
        let instance = unsafe {
            entry.create_instance(
                &vk::InstanceCreateInfo::default().application_info(&app),
                None,
            )
        }?;
        let result = (|| {
            let physical = match select_hardware(&instance) {
                Err(_) if allow_software => select_software(&instance)?,
                other => other?,
            };
            // SAFETY: physical belongs to this live instance.
            let families =
                unsafe { instance.get_physical_device_queue_family_properties(physical) };
            let family = families
                .iter()
                .position(|family| {
                    family.queue_count > 0
                        && family
                            .queue_flags
                            .contains(vk::QueueFlags::GRAPHICS | vk::QueueFlags::COMPUTE)
                })
                .or_else(|| {
                    families.iter().position(|family| {
                        family.queue_count > 0
                            && family.queue_flags.contains(vk::QueueFlags::GRAPHICS)
                    })
                })
                .ok_or(GpuError::Invalid("no hardware graphics queue"))?
                as u32;
            let priorities = [1.0];
            let queues = [vk::DeviceQueueCreateInfo::default()
                .queue_family_index(family)
                .queue_priorities(&priorities)];
            let mut enabled_exts = device_extensions.to_vec();
            let mut has_queue_family_foreign = false;
            if !device_extensions.is_empty() {
                // SAFETY: physical belongs to this live instance.
                if let Ok(available) =
                    unsafe { instance.enumerate_device_extension_properties(physical) }
                {
                    let foreign_name = ash::ext::queue_family_foreign::NAME;
                    let supported = available.iter().any(|prop| {
                        // SAFETY: Vulkan guarantees extension_name is NUL-terminated.
                        let name = unsafe { CStr::from_ptr(prop.extension_name.as_ptr()) };
                        name == foreign_name
                    });
                    if supported {
                        enabled_exts.push(foreign_name.as_ptr());
                        has_queue_family_foreign = true;
                    }
                }
            }
            let create_info = vk::DeviceCreateInfo::default()
                .queue_create_infos(&queues)
                .enabled_extension_names(&enabled_exts);
            // SAFETY: selected family exposes queue zero; priorities & extensions live during creation.
            let device = unsafe { instance.create_device(physical, &create_info, None) }?;
            Ok((physical, family, device, has_queue_family_foreign))
        })();
        let (physical, family, device, has_queue_family_foreign) = match result {
            Ok(value) => value,
            Err(error) => {
                // SAFETY: no device was created successfully; this call owns the instance.
                unsafe {
                    instance.destroy_instance(None);
                }
                return Err(error);
            }
        };
        Self::assemble(
            entry,
            instance,
            physical,
            device,
            family,
            0,
            true,
            allow_software,
            has_queue_family_foreign,
        )
    }

    /// Borrows app-owned graphics objects for the provider's session lifetime.
    ///
    /// # Safety
    /// All handles must be live, compatible Vulkan objects. Queue index must
    /// have been created. The app must serialize its use of this queue with
    /// provider graphics calls and keep instance/device alive until all provider
    /// sessions/resources/jobs are destroyed. This wrapper never destroys them.
    pub unsafe fn borrow_vulkan(
        instance: vk::Instance,
        physical: vk::PhysicalDevice,
        device: vk::Device,
        family: u32,
        index: u32,
    ) -> Result<Self, GpuError> {
        if instance == vk::Instance::null()
            || physical == vk::PhysicalDevice::null()
            || device == vk::Device::null()
        {
            return Err(GpuError::Invalid("null Vulkan binding"));
        }
        // SAFETY: loader ownership retained; caller guarantees a compatible live instance/device.
        let entry =
            unsafe { Entry::load() }.map_err(|error| GpuError::Loader(error.to_string()))?;
        // SAFETY: caller guarantees that instance belongs to this Vulkan loader.
        let loaded_instance = unsafe { ash::Instance::load(entry.static_fn(), instance) };
        // SAFETY: caller guarantees the device belongs to this live instance.
        let loaded_device = unsafe { ash::Device::load(loaded_instance.fp_v1_0(), device) };
        Self::assemble(
            entry,
            loaded_instance,
            physical,
            loaded_device,
            family,
            index,
            false,
            false,
            false,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn assemble(
        entry: Entry,
        instance: ash::Instance,
        physical: vk::PhysicalDevice,
        device: ash::Device,
        family: u32,
        index: u32,
        owns_device: bool,
        allow_software: bool,
        has_queue_family_foreign: bool,
    ) -> Result<Self, GpuError> {
        // SAFETY: callers above created or borrowed compatible live graphics handles.
        let (properties, device_uuid, memory, families) = unsafe {
            let properties = instance.get_physical_device_properties(physical);
            // Borrowed instances or physical devices may be Vulkan 1.0 where
            // vkGetPhysicalDeviceProperties2 is unavailable; query UUID only
            // when both the physical device supports 1.1+ and the proc exists.
            let has_props2 = properties.api_version >= vk::API_VERSION_1_1
                && (owns_device
                    || entry
                        .get_instance_proc_addr(
                            instance.handle(),
                            c"vkGetPhysicalDeviceProperties2".as_ptr(),
                        )
                        .is_some());
            let device_uuid = if has_props2 {
                let mut id_props = vk::PhysicalDeviceIDProperties::default();
                let mut props2 = vk::PhysicalDeviceProperties2::default().push_next(&mut id_props);
                instance.get_physical_device_properties2(physical, &mut props2);
                id_props.device_uuid
            } else {
                [0_u8; 16]
            };
            (
                properties,
                device_uuid,
                instance.get_physical_device_memory_properties(physical),
                instance.get_physical_device_queue_family_properties(physical),
            )
        };
        let supported = matches!(
            properties.device_type,
            vk::PhysicalDeviceType::DISCRETE_GPU | vk::PhysicalDeviceType::INTEGRATED_GPU
        ) || (allow_software
            && properties.device_type == vk::PhysicalDeviceType::CPU);
        if !supported
            || families.get(family as usize).is_none_or(|value| {
                index >= value.queue_count || !value.queue_flags.contains(vk::QueueFlags::GRAPHICS)
            })
        {
            if owns_device {
                // SAFETY: this unsuccessful lab initialization owns these unused objects.
                unsafe {
                    device.destroy_device(None);
                    instance.destroy_instance(None);
                }
            }
            return Err(GpuError::Invalid(
                "unsupported hardware device/graphics queue",
            ));
        }
        // SAFETY: Vulkan's fixed device_name is NUL-terminated by its ABI contract.
        let name = unsafe { CStr::from_ptr(properties.device_name.as_ptr()) }
            .to_string_lossy()
            .into_owned();
        // SAFETY: queue index was checked and caller guarantees it was created.
        let queue = unsafe { device.get_device_queue(family, index) };
        let timestamp_valid_bits = families
            .get(family as usize)
            .map_or(0, |f| f.timestamp_valid_bits);
        let timestamp_period = properties.limits.timestamp_period;
        let buffer_copy_row_pitch_alignment = properties
            .limits
            .optimal_buffer_copy_row_pitch_alignment
            .max(1);
        Ok(Self(Arc::new(DeviceInner {
            _entry: entry,
            instance,
            physical,
            device,
            queue,
            queue_family: family,
            queue_lock: Mutex::new(()),
            timestamp_period,
            timestamp_valid_bits,
            vendor_id: properties.vendor_id,
            device_uuid,
            buffer_copy_row_pitch_alignment,
            has_queue_family_foreign,
            memory,
            name,
            owns_device,
        })))
    }

    pub fn name(&self) -> &str {
        &self.0.name
    }
    pub fn vendor_id(&self) -> u32 {
        self.0.vendor_id
    }
    pub fn is_nvidia(&self) -> bool {
        self.0.vendor_id == 0x10DE
    }
    pub fn instance_handle(&self) -> vk::Instance {
        self.0.instance.handle()
    }
    pub fn physical_handle(&self) -> vk::PhysicalDevice {
        self.0.physical
    }
    pub fn device_handle(&self) -> vk::Device {
        self.0.device.handle()
    }
    pub fn queue_family(&self) -> u32 {
        self.0.queue_family
    }

    pub(crate) fn external_queue_family(&self) -> u32 {
        if self.0.has_queue_family_foreign {
            vk::QUEUE_FAMILY_FOREIGN_EXT
        } else {
            vk::QUEUE_FAMILY_EXTERNAL
        }
    }

    /// Raw `VkFormat` to import a scanout buffer with DRM fourcc
    /// `drm_format` and `modifier` in `plane_count` memory planes, when this
    /// GPU can sample it.
    pub fn scanout_import_format(
        &self,
        drm_format: u32,
        modifier: u64,
        plane_count: u8,
    ) -> Option<u32> {
        let format = scanout_vk_format(drm_format)?;
        (self.sampled_modifier_planes(format, modifier) == Some(u32::from(plane_count)))
            .then_some(format.as_raw() as u32)
    }

    /// Memory planes Vulkan expects for `format` with this DRM `modifier`,
    /// when it can import and sample such an image; `None` otherwise.
    ///
    /// Scanout buffers of Intel DG2 use CCS modifiers that some drivers only
    /// scan out, so the desktop capture asks before importing one.
    pub fn sampled_modifier_planes(&self, format: vk::Format, modifier: u64) -> Option<u32> {
        let instance = &self.0.instance;
        let mut list = vk::DrmFormatModifierPropertiesListEXT::default();
        let mut properties = vk::FormatProperties2::default().push_next(&mut list);
        // SAFETY: the physical device belongs to this live instance and the
        // chained struct asks only for the modifier count.
        unsafe {
            instance.get_physical_device_format_properties2(
                self.0.physical,
                format,
                &mut properties,
            );
        }
        let count = list.drm_format_modifier_count as usize;
        if count == 0 {
            return None;
        }
        let mut modifiers = vec![vk::DrmFormatModifierPropertiesEXT::default(); count];
        let mut list = vk::DrmFormatModifierPropertiesListEXT::default()
            .drm_format_modifier_properties(&mut modifiers);
        let mut properties = vk::FormatProperties2::default().push_next(&mut list);
        // SAFETY: as above; `modifiers` has room for `count` entries.
        unsafe {
            instance.get_physical_device_format_properties2(
                self.0.physical,
                format,
                &mut properties,
            );
        }
        let filled = list.drm_format_modifier_count as usize;
        modifiers[..filled.min(count)]
            .iter()
            .find(|entry| {
                entry.drm_format_modifier == modifier
                    && entry
                        .drm_format_modifier_tiling_features
                        .contains(vk::FormatFeatureFlags::SAMPLED_IMAGE)
            })
            .map(|entry| entry.drm_format_modifier_plane_count)
    }

    /// Lifecycle-only native quiescence, including app producer work that was
    /// never captured. Never call in a frame callback. A hung GPU driver is not
    /// made bounded by the laboratory's CPU queue/deadline rules.
    pub fn quiesce_lifecycle(&self) -> Result<(), GpuError> {
        let _guard = self
            .0
            .queue_lock
            .lock()
            .map_err(|_| GpuError::Invalid("GPU queue lock poisoned"))?;
        // SAFETY: caller serializes teardown with app/provider queue usage; this
        // live device owns or borrows all resources that are about to be dropped.
        unsafe { self.0.device.device_wait_idle() }.map_err(Into::into)
    }

    /// Property flags of memory type `index` (empty when out of range).
    pub(crate) fn memory_type_flags(&self, index: u32) -> vk::MemoryPropertyFlags {
        if index < self.0.memory.memory_type_count {
            self.0.memory.memory_types[index as usize].property_flags
        } else {
            vk::MemoryPropertyFlags::empty()
        }
    }

    pub(crate) fn memory_type(
        &self,
        mask: u32,
        flags: vk::MemoryPropertyFlags,
    ) -> Result<u32, GpuError> {
        (0..self.0.memory.memory_type_count)
            .find(|index| {
                mask & (1 << index) != 0
                    && self.0.memory.memory_types[*index as usize]
                        .property_flags
                        .contains(flags)
            })
            .ok_or(GpuError::Invalid("required GPU memory type unavailable"))
    }

    pub fn create_rgba_image(
        &self,
        width: u32,
        height: u32,
        layers: u32,
    ) -> Result<Arc<GpuImage>, GpuError> {
        self.create_rgba_image_usage(width, height, layers, vk::ImageUsageFlags::empty())
    }

    pub(crate) fn create_rgba_image_usage(
        &self,
        width: u32,
        height: u32,
        layers: u32,
        extra_usage: vk::ImageUsageFlags,
    ) -> Result<Arc<GpuImage>, GpuError> {
        let bytes = rgba_bytes(width, height, layers)?;
        let info = vk::ImageCreateInfo::default()
            .image_type(vk::ImageType::TYPE_2D)
            .format(vk::Format::R8G8B8A8_UNORM)
            .extent(vk::Extent3D {
                width,
                height,
                depth: 1,
            })
            .mip_levels(1)
            .array_layers(layers)
            .samples(vk::SampleCountFlags::TYPE_1)
            .tiling(vk::ImageTiling::OPTIMAL)
            .usage(
                vk::ImageUsageFlags::COLOR_ATTACHMENT
                    | vk::ImageUsageFlags::TRANSFER_SRC
                    | vk::ImageUsageFlags::TRANSFER_DST
                    | extra_usage,
            )
            .sharing_mode(vk::SharingMode::EXCLUSIVE)
            .initial_layout(vk::ImageLayout::UNDEFINED);
        // SAFETY: image description is bounded and initialized; this context owns its allocation.
        let image = unsafe { self.0.device.create_image(&info, None) }?;
        // SAFETY: image was created on this live device.
        let requirements = unsafe { self.0.device.get_image_memory_requirements(image) };
        let memory = match self
            .memory_type(
                requirements.memory_type_bits,
                vk::MemoryPropertyFlags::DEVICE_LOCAL,
            )
            .and_then(|kind| {
                // SAFETY: requirements came from this image; selected memory type matches its mask.
                unsafe {
                    self.0.device.allocate_memory(
                        &vk::MemoryAllocateInfo::default()
                            .allocation_size(requirements.size)
                            .memory_type_index(kind),
                        None,
                    )
                }
                .map_err(Into::into)
            }) {
            Ok(memory) => memory,
            Err(error) => {
                // SAFETY: unbound image has never been submitted.
                unsafe {
                    self.0.device.destroy_image(image, None);
                }
                return Err(error);
            }
        };
        let result = Arc::new(GpuImage {
            device: self.clone(),
            image,
            memory,
            width,
            height,
            layers,
            bytes,
            initialized: AtomicU8::new(0),
        });
        // SAFETY: compatible owned allocation is large enough at aligned offset zero.
        unsafe { self.0.device.bind_image_memory(image, memory, 0) }?;
        Ok(result)
    }

    /// Initializes an owned source image. Lifecycle/lab operation, never capture hot path.
    pub fn initialize_source(&self, image: &GpuImage, colors: &[[f32; 4]]) -> Result<(), GpuError> {
        if !Arc::ptr_eq(&self.0, &image.device.0)
            || colors.len() != image.layers as usize
            || colors.iter().flatten().any(|x| !x.is_finite())
        {
            return Err(GpuError::Invalid("source initialization mismatch"));
        }
        if image
            .initialized
            .compare_exchange(0, 1, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return Err(GpuError::Invalid("source image already initialized/in use"));
        }
        let _queue_guard = self
            .0
            .queue_lock
            .lock()
            .map_err(|_| GpuError::Invalid("GPU queue lock poisoned"))?;
        // SAFETY: one-shot work owns its pool/fence and initializes this previously
        // unused source before exposing it to a session/app. A bounded wait is
        // allowed here, not in capture submission or normal frame callbacks.
        unsafe {
            let pool = self.0.device.create_command_pool(
                &vk::CommandPoolCreateInfo::default().queue_family_index(self.0.queue_family),
                None,
            )?;
            let work = (|| {
                let command = self.0.device.allocate_command_buffers(
                    &vk::CommandBufferAllocateInfo::default()
                        .command_pool(pool)
                        .level(vk::CommandBufferLevel::PRIMARY)
                        .command_buffer_count(1),
                )?[0];
                self.0.device.begin_command_buffer(
                    command,
                    &vk::CommandBufferBeginInfo::default()
                        .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
                )?;
                let range = vk::ImageSubresourceRange::default()
                    .aspect_mask(vk::ImageAspectFlags::COLOR)
                    .level_count(1)
                    .layer_count(image.layers);
                let barrier = vk::ImageMemoryBarrier::default()
                    .image(image.image)
                    .subresource_range(range)
                    .old_layout(vk::ImageLayout::UNDEFINED)
                    .new_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
                    .dst_access_mask(vk::AccessFlags::TRANSFER_WRITE)
                    .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                    .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED);
                self.0.device.cmd_pipeline_barrier(
                    command,
                    vk::PipelineStageFlags::TOP_OF_PIPE,
                    vk::PipelineStageFlags::TRANSFER,
                    vk::DependencyFlags::empty(),
                    &[],
                    &[],
                    &[barrier],
                );
                for (layer, color) in colors.iter().enumerate() {
                    let range = range.base_array_layer(layer as u32).layer_count(1);
                    self.0.device.cmd_clear_color_image(
                        command,
                        image.image,
                        vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                        &vk::ClearColorValue { float32: *color },
                        &[range],
                    );
                }
                let barrier = barrier
                    .old_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
                    .new_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)
                    .src_access_mask(vk::AccessFlags::TRANSFER_WRITE)
                    .dst_access_mask(
                        vk::AccessFlags::COLOR_ATTACHMENT_READ
                            | vk::AccessFlags::COLOR_ATTACHMENT_WRITE,
                    );
                self.0.device.cmd_pipeline_barrier(
                    command,
                    vk::PipelineStageFlags::TRANSFER,
                    vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT,
                    vk::DependencyFlags::empty(),
                    &[],
                    &[],
                    &[barrier],
                );
                self.0.device.end_command_buffer(command)?;
                let fence = self
                    .0
                    .device
                    .create_fence(&vk::FenceCreateInfo::default(), None)?;
                let commands = [command];
                let result = self
                    .0
                    .device
                    .queue_submit(
                        self.0.queue,
                        &[vk::SubmitInfo::default().command_buffers(&commands)],
                        fence,
                    )
                    .and_then(|()| self.0.device.wait_for_fences(&[fence], true, 5_000_000_000));
                if result.is_err() {
                    let _ = self.0.device.device_wait_idle();
                }
                self.0.device.destroy_fence(fence, None);
                result
            })();
            self.0.device.destroy_command_pool(pool, None);
            work?;
        }
        image.initialized.store(2, Ordering::Release);
        Ok(())
    }

    /// Paints a lab application's acquired/waited Vulkan color image. This is
    /// finite test rendering with a fence wait, not a runtime capture operation.
    ///
    /// # Safety
    /// Image must be live on this device, RGBA8 UNORM with transfer-destination
    /// usage, exactly colors.len() layers, and in COLOR_ATTACHMENT_OPTIMAL.
    /// The caller owns the image lease, serializes queue use, and keeps it alive
    /// until this call finishes. Never use a released foreign runtime image.
    pub unsafe fn paint_lab_swapchain(
        &self,
        image: vk::Image,
        colors: &[[f32; 4]],
    ) -> Result<(), GpuError> {
        if image == vk::Image::null()
            || !(1..=2).contains(&colors.len())
            || colors.iter().flatten().any(|value| !value.is_finite())
        {
            return Err(GpuError::Invalid("unsupported lab paint request"));
        }
        let _guard = self
            .0
            .queue_lock
            .lock()
            .map_err(|_| GpuError::Invalid("GPU queue lock poisoned"))?;
        // SAFETY: caller holds the image lease and supplies the documented native
        // layout/usage. Only this finite lab command touches the serialized queue.
        unsafe {
            let pool = self.0.device.create_command_pool(
                &vk::CommandPoolCreateInfo::default().queue_family_index(self.0.queue_family),
                None,
            )?;
            let work = (|| {
                let command = self.0.device.allocate_command_buffers(
                    &vk::CommandBufferAllocateInfo::default()
                        .command_pool(pool)
                        .command_buffer_count(1)
                        .level(vk::CommandBufferLevel::PRIMARY),
                )?[0];
                self.0.device.begin_command_buffer(
                    command,
                    &vk::CommandBufferBeginInfo::default()
                        .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
                )?;
                let range = vk::ImageSubresourceRange::default()
                    .aspect_mask(vk::ImageAspectFlags::COLOR)
                    .level_count(1)
                    .layer_count(colors.len() as u32);
                let barrier = vk::ImageMemoryBarrier::default()
                    .image(image)
                    .subresource_range(range)
                    .old_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)
                    .new_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
                    .src_access_mask(vk::AccessFlags::MEMORY_READ | vk::AccessFlags::MEMORY_WRITE)
                    .dst_access_mask(vk::AccessFlags::TRANSFER_WRITE)
                    .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                    .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED);
                self.0.device.cmd_pipeline_barrier(
                    command,
                    vk::PipelineStageFlags::ALL_COMMANDS,
                    vk::PipelineStageFlags::TRANSFER,
                    vk::DependencyFlags::empty(),
                    &[],
                    &[],
                    &[barrier],
                );
                for (layer, color) in colors.iter().enumerate() {
                    self.0.device.cmd_clear_color_image(
                        command,
                        image,
                        vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                        &vk::ClearColorValue { float32: *color },
                        &[range.base_array_layer(layer as u32).layer_count(1)],
                    );
                }
                let restore = barrier
                    .old_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
                    .new_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)
                    .src_access_mask(vk::AccessFlags::TRANSFER_WRITE)
                    .dst_access_mask(
                        vk::AccessFlags::COLOR_ATTACHMENT_READ
                            | vk::AccessFlags::COLOR_ATTACHMENT_WRITE,
                    );
                self.0.device.cmd_pipeline_barrier(
                    command,
                    vk::PipelineStageFlags::TRANSFER,
                    vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT,
                    vk::DependencyFlags::empty(),
                    &[],
                    &[],
                    &[restore],
                );
                self.0.device.end_command_buffer(command)?;
                let fence = self
                    .0
                    .device
                    .create_fence(&vk::FenceCreateInfo::default(), None)?;
                let commands = [command];
                let result = self
                    .0
                    .device
                    .queue_submit(
                        self.0.queue,
                        &[vk::SubmitInfo::default().command_buffers(&commands)],
                        fence,
                    )
                    .and_then(|()| self.0.device.wait_for_fences(&[fence], true, 5_000_000_000));
                if result.is_err() {
                    let _ = self.0.device.device_wait_idle();
                }
                self.0.device.destroy_fence(fence, None);
                result
            })();
            self.0.device.destroy_command_pool(pool, None);
            work?;
        }
        Ok(())
    }
}

pub(crate) fn rgba_bytes(width: u32, height: u32, layers: u32) -> Result<usize, GpuError> {
    if width == 0 || height == 0 || !(1..=2).contains(&layers) {
        return Err(GpuError::Invalid("invalid RGBA extent/layers"));
    }
    let bytes = (width as usize)
        .checked_mul(height as usize)
        .and_then(|x| x.checked_mul(layers as usize))
        .and_then(|x| x.checked_mul(4))
        .filter(|bytes| *bytes <= MAX_RGBA_BYTES)
        .ok_or(GpuError::Invalid("RGBA storage exceeds bound"))?;
    Ok(bytes)
}

pub struct GpuImage {
    pub(crate) device: GpuDevice,
    pub(crate) image: vk::Image,
    memory: vk::DeviceMemory,
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) layers: u32,
    bytes: usize,
    pub(crate) initialized: AtomicU8,
}
impl GpuImage {
    pub fn handle(&self) -> vk::Image {
        self.image
    }
    pub fn width(&self) -> u32 {
        self.width
    }
    pub fn height(&self) -> u32 {
        self.height
    }
    pub fn layers(&self) -> u32 {
        self.layers
    }
    pub fn storage_bytes(&self) -> usize {
        self.bytes
    }
}
impl Drop for GpuImage {
    fn drop(&mut self) {
        // SAFETY: outstanding capture jobs retain Arc<GpuImage> through fence
        // completion. Borrowed app work must be quiesced by the provider's
        // lifecycle contract before releasing its final image owner.
        unsafe {
            self.device.0.device.destroy_image(self.image, None);
            self.device.0.device.free_memory(self.memory, None);
        }
    }
}

/// Vulkan format of a scanout buffer with DRM fourcc `drm_format`, for the
/// formats compositors scan out. The alpha of `X` formats is never read.
pub fn scanout_vk_format(drm_format: u32) -> Option<vk::Format> {
    Some(match &drm_format.to_le_bytes() {
        b"XR24" | b"AR24" => vk::Format::B8G8R8A8_UNORM,
        b"XB24" | b"AB24" => vk::Format::R8G8B8A8_UNORM,
        b"XR30" | b"AR30" => vk::Format::A2R10G10B10_UNORM_PACK32,
        b"XB30" | b"AB30" => vk::Format::A2B10G10R10_UNORM_PACK32,
        _ => return None,
    })
}

fn select_software(instance: &ash::Instance) -> Result<vk::PhysicalDevice, GpuError> {
    // SAFETY: caller supplies a live instance (ash's enumeration ABI).
    unsafe { instance.enumerate_physical_devices() }?
        .into_iter()
        .find(|device| {
            // SAFETY: enumerated devices belong to the live supplied instance.
            unsafe { instance.get_physical_device_properties(*device) }.device_type
                == vk::PhysicalDeviceType::CPU
        })
        .ok_or(GpuError::Invalid(
            "no Vulkan device, not even a software one",
        ))
}

pub fn select_hardware(instance: &ash::Instance) -> Result<vk::PhysicalDevice, GpuError> {
    // SAFETY: caller supplies a live instance (ash's enumeration ABI).
    unsafe { instance.enumerate_physical_devices() }?
        .into_iter()
        .find(|device| {
            // SAFETY: enumerated devices belong to the live supplied instance.
            matches!(
                unsafe { instance.get_physical_device_properties(*device) }.device_type,
                vk::PhysicalDeviceType::DISCRETE_GPU | vk::PhysicalDeviceType::INTEGRATED_GPU
            )
        })
        .ok_or(GpuError::Invalid(
            "no hardware Vulkan device; software fallback disabled",
        ))
}

#[cfg(test)]
mod tests {
    #[test]
    fn scanout_formats_map_to_vulkan() {
        use ash::vk;
        let fourcc = |code: &[u8; 4]| u32::from_le_bytes(*code);
        let format = |code| super::scanout_vk_format(fourcc(code));
        assert_eq!(format(b"XR24"), Some(vk::Format::B8G8R8A8_UNORM));
        assert_eq!(format(b"AR24"), Some(vk::Format::B8G8R8A8_UNORM));
        assert_eq!(format(b"AB24"), Some(vk::Format::R8G8B8A8_UNORM));
        assert_eq!(format(b"XR30"), Some(vk::Format::A2R10G10B10_UNORM_PACK32));
        assert_eq!(format(b"NV12"), None);
    }

    #[test]
    fn allocation_bounds_precede_native_calls() {
        assert_eq!(super::rgba_bytes(64, 64, 2).unwrap(), 32768);
        for (w, h, layers) in [
            (0, 64, 1),
            (64, 0, 1),
            (64, 64, 0),
            (64, 64, 3),
            (u32::MAX, u32::MAX, 2),
        ] {
            assert!(super::rgba_bytes(w, h, layers).is_err());
        }
    }
}
