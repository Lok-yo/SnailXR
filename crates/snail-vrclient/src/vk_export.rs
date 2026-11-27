//! GPU-to-GPU Vulkan DMA-BUF + sync_fd export pool for `IVRCompositor::Submit`.
//! Copies/resolves game textures strictly in VRAM without CPU pixel readback.

use std::ffi::CStr;
use std::os::fd::{FromRawFd, OwnedFd};

use ash::{vk, vk::Handle};
use snail_local_ipc::{RegisterImageMsg, UnregisterImageMsg};

use crate::abi::VRVulkanTextureData_t;

const DRM_FORMAT_MOD_LINEAR: u64 = 0;
const DRM_FORMAT_MOD_INVALID: u64 = u64::MAX;
const MAX_EXPORT_SLOTS: usize = 8;
const MAX_AUX_EXPORT_SLOTS: usize = 8;

/// Required Vulkan extensions advertised via `IVRCompositor::GetVulkan*ExtensionsRequired`.
/// Must be non-empty because Proton/DXVK splits the instance extension registry string.
pub const REQUIRED_INSTANCE_EXTENSIONS: &str =
    "VK_KHR_get_physical_device_properties2 VK_KHR_external_memory_capabilities VK_KHR_external_semaphore_capabilities";
pub const REQUIRED_DEVICE_EXTENSIONS: &str =
    "VK_KHR_external_memory_fd VK_EXT_external_memory_dma_buf VK_EXT_image_drm_format_modifier VK_KHR_external_semaphore_fd";
/// Proton's `vrclient` only translates `VK_KHR_external_*_fd` -> `_win32`; Linux-only DMA-BUF/DRM
/// names break `winevulkan.dll::vkCreateDevice` (`VK_ERROR_EXTENSION_NOT_PRESENT`).
pub const REQUIRED_DEVICE_EXTENSIONS_PROTON: &str =
    "VK_KHR_external_memory_fd VK_KHR_external_semaphore_fd";

pub fn required_device_extensions() -> &'static str {
    if std::env::var_os("PROTON_VR_RUNTIME").is_some()
        || std::env::var_os("WINELOADERNOEXEC").is_some()
        || std::env::var_os("WINEPREFIX").is_some()
    {
        REQUIRED_DEVICE_EXTENSIONS_PROTON
    } else {
        REQUIRED_DEVICE_EXTENSIONS
    }
}

pub fn select_vulkan_physical_device(instance_raw: usize) -> Option<u64> {
    if instance_raw == 0 {
        return None;
    }
    // SAFETY: Caller guarantees `instance_raw` is a live `VkInstance` handle created by app.
    unsafe {
        let entry = ash::Entry::load().ok()?;
        let instance = ash::Instance::load(
            entry.static_fn(),
            vk::Instance::from_raw(instance_raw as u64),
        );
        let devices = instance.enumerate_physical_devices().ok()?;
        let pick_type = |wanted: vk::PhysicalDeviceType| {
            devices
                .iter()
                .copied()
                .find(|&pd| instance.get_physical_device_properties(pd).device_type == wanted)
        };
        pick_type(vk::PhysicalDeviceType::DISCRETE_GPU)
            .or_else(|| pick_type(vk::PhysicalDeviceType::INTEGRATED_GPU))
            .map(|pd| pd.as_raw())
    }
}

pub fn device_extension_list(
    entry: &ash::Entry,
    instance: &ash::Instance,
    physical: vk::PhysicalDevice,
) -> Vec<String> {
    let _ = entry;
    // SAFETY: physical belongs to live instance.
    unsafe { instance.enumerate_device_extension_properties(physical) }
        .unwrap_or_default()
        .into_iter()
        .filter_map(|p| {
            // SAFETY: extension_name is NUL-terminated fixed C char array returned by Vulkan.
            unsafe { CStr::from_ptr(p.extension_name.as_ptr()) }
                .to_str()
                .ok()
                .map(str::to_owned)
        })
        .collect()
}

pub struct ExportOutcome {
    pub image_id: u64,
    pub register: Option<(RegisterImageMsg, OwnedFd)>,
    pub unregisters: Vec<UnregisterImageMsg>,
    pub sync_fd: Option<OwnedFd>,
}

type AcquiredSlot = (
    usize,
    Option<(RegisterImageMsg, OwnedFd)>,
    Vec<UnregisterImageMsg>,
);

struct ExportSlot {
    image_id: u64,
    width: u32,
    height: u32,
    format: vk::Format,
    drm_modifier: u64,
    stride: u32,
    offset: u32,
    mem_size: u64,
    last_used_tick: u64,
    owner_key: u64,
    image: vk::Image,
    memory: vk::DeviceMemory,
    cmd: vk::CommandBuffer,
    fence: vk::Fence,
    sync_sem: vk::Semaphore,
}

pub struct VulkanExportBridge {
    _entry: ash::Entry,
    instance: ash::Instance,
    physical: vk::PhysicalDevice,
    device: ash::Device,
    device_raw: usize,
    queue: vk::Queue,
    queue_family: u32,
    mem_props: vk::PhysicalDeviceMemoryProperties,
    ext_mem_fd: ash::khr::external_memory_fd::Device,
    ext_sem_fd: ash::khr::external_semaphore_fd::Device,
    ext_mod: ash::ext::image_drm_format_modifier::Device,
    has_drm_mod_ext: bool,
    has_sync_fd_ext: bool,
    cmd_pool: vk::CommandPool,
    slots: Vec<ExportSlot>,
    aux_slots: Vec<ExportSlot>,
    next_image_id: u64,
    tick: u64,
}

impl Drop for VulkanExportBridge {
    fn drop(&mut self) {
        for slot in self.slots.drain(..).chain(self.aux_slots.drain(..)) {
            // SAFETY: caller drops bridge after stopping submission work; wait each slot fence
            // cleanly rather than forcing device_wait_idle on a shared app VkDevice.
            unsafe {
                let _ = self
                    .device
                    .wait_for_fences(&[slot.fence], true, 500_000_000);
                self.device.destroy_fence(slot.fence, None);
                self.device.destroy_semaphore(slot.sync_sem, None);
                self.device.destroy_image(slot.image, None);
                self.device.free_memory(slot.memory, None);
            }
        }
        // SAFETY: cmd_pool was created by this bridge on self.device.
        unsafe {
            self.device.destroy_command_pool(self.cmd_pool, None);
        }
    }
}

impl VulkanExportBridge {
    /// Borrows the game's Vulkan handles from `VRVulkanTextureData_t` without taking ownership
    /// of `VkInstance`/`VkDevice`/`VkQueue`.
    pub fn for_texture(tex: &VRVulkanTextureData_t) -> Result<Self, String> {
        if tex.m_pInstance.is_null()
            || tex.m_pPhysicalDevice.is_null()
            || tex.m_pDevice.is_null()
            || tex.m_pQueue.is_null()
        {
            return Err("null Vulkan handle in VRVulkanTextureData_t".into());
        }
        // SAFETY: app guarantees handles in VRVulkanTextureData_t stay live during submission.
        unsafe {
            let entry = ash::Entry::load().map_err(|e| format!("Vulkan loader: {e}"))?;
            let instance = ash::Instance::load(
                entry.static_fn(),
                vk::Instance::from_raw(tex.m_pInstance as u64),
            );
            let physical = vk::PhysicalDevice::from_raw(tex.m_pPhysicalDevice as u64);
            let device = ash::Device::load(
                instance.fp_v1_0(),
                vk::Device::from_raw(tex.m_pDevice as u64),
            );
            let queue = vk::Queue::from_raw(tex.m_pQueue as u64);
            let mem_props = instance.get_physical_device_memory_properties(physical);
            let exts = device_extension_list(&entry, &instance, physical);
            if instance
                .get_device_proc_addr(device.handle(), c"vkGetMemoryFdKHR".as_ptr())
                .is_none()
            {
                return Err("vkGetMemoryFdKHR unavailable on VkDevice".into());
            }
            let has_drm_mod_ext = exts.iter().any(|e| e == "VK_EXT_image_drm_format_modifier")
                && instance
                    .get_device_proc_addr(
                        device.handle(),
                        c"vkGetImageDrmFormatModifierPropertiesEXT".as_ptr(),
                    )
                    .is_some();
            let has_sync_fd_ext = exts.iter().any(|e| e == "VK_KHR_external_semaphore_fd")
                && instance
                    .get_device_proc_addr(device.handle(), c"vkGetSemaphoreFdKHR".as_ptr())
                    .is_some();

            let ext_mem_fd = ash::khr::external_memory_fd::Device::new(&instance, &device);
            let ext_sem_fd = ash::khr::external_semaphore_fd::Device::new(&instance, &device);
            let ext_mod = ash::ext::image_drm_format_modifier::Device::new(&instance, &device);

            let cmd_pool = device
                .create_command_pool(
                    &vk::CommandPoolCreateInfo::default()
                        .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER)
                        .queue_family_index(tex.m_nQueueFamilyIndex),
                    None,
                )
                .map_err(|e| format!("create Vulkan cmd pool: {e:?}"))?;

            Ok(Self {
                _entry: entry,
                instance,
                physical,
                device,
                device_raw: tex.m_pDevice as usize,
                queue,
                queue_family: tex.m_nQueueFamilyIndex,
                mem_props,
                ext_mem_fd,
                ext_sem_fd,
                ext_mod,
                has_drm_mod_ext,
                has_sync_fd_ext,
                cmd_pool,
                slots: Vec::with_capacity(MAX_EXPORT_SLOTS),
                aux_slots: Vec::with_capacity(MAX_AUX_EXPORT_SLOTS),
                next_image_id: 1,
                tick: 0,
            })
        }
    }

    pub fn matches_device(&self, tex: &VRVulkanTextureData_t) -> bool {
        self.device_raw == (tex.m_pDevice as usize) && self.queue_family == tex.m_nQueueFamilyIndex
    }

    pub fn submit_copy(
        &mut self,
        eye: u8,
        tex: &VRVulkanTextureData_t,
        src_array_layer: u32,
    ) -> Result<ExportOutcome, String> {
        self.submit_copy_into(false, u64::from(eye), tex, src_array_layer, false)
    }

    /// Exports an auxiliary texture (overlay or skybox override) using a separate slot pool
    /// and waits cleanly on its copy fence so `RegisterImage` completes before use.
    pub fn submit_aux_copy(
        &mut self,
        owner_key: u64,
        tex: &VRVulkanTextureData_t,
        src_array_layer: u32,
    ) -> Result<ExportOutcome, String> {
        self.submit_copy_into(true, owner_key, tex, src_array_layer, true)
    }

    /// Releases any auxiliary export slot pinned by `owner_key` and returns `UnregisterImageMsg`.
    pub fn clear_aux_owner(&mut self, owner_key: u64) -> Option<UnregisterImageMsg> {
        let pos = self
            .aux_slots
            .iter()
            .position(|s| s.owner_key == owner_key)?;
        let old = self.aux_slots.swap_remove(pos);
        let id = old.image_id;
        // SAFETY: wait copy fence cleanly before freeing GPU memory/image.
        unsafe {
            let _ = self.device.wait_for_fences(&[old.fence], true, 500_000_000);
            self.device.destroy_fence(old.fence, None);
            self.device.destroy_semaphore(old.sync_sem, None);
            self.device.destroy_image(old.image, None);
            self.device.free_memory(old.memory, None);
        }
        Some(UnregisterImageMsg { image_id: id })
    }

    fn submit_copy_into(
        &mut self,
        into_aux: bool,
        owner_key: u64,
        tex: &VRVulkanTextureData_t,
        src_array_layer: u32,
        wait_sync: bool,
    ) -> Result<ExportOutcome, String> {
        if tex.m_nImage == 0 || tex.m_nWidth == 0 || tex.m_nHeight == 0 {
            return Err("invalid Vulkan source image or zero extent".into());
        }
        let format = vk::Format::from_raw(tex.m_nFormat as i32);
        let (slot_idx, reg, unregisters) =
            self.acquire_slot(into_aux, owner_key, tex.m_nWidth, tex.m_nHeight, format)?;
        let slot = if into_aux {
            &self.aux_slots[slot_idx]
        } else {
            &self.slots[slot_idx]
        };

        let src_image = vk::Image::from_raw(tex.m_nImage);
        // SAFETY: `slot.fence` was waited on during `acquire_slot`; queue execution belongs
        // to the render thread calling `IVRCompositor::Submit` / `IVROverlay::SetOverlayTexture`.
        unsafe {
            self.device
                .reset_fences(&[slot.fence])
                .map_err(|e| format!("reset fence: {e:?}"))?;
            self.device
                .reset_command_buffer(slot.cmd, vk::CommandBufferResetFlags::empty())
                .map_err(|e| format!("reset cmd: {e:?}"))?;
            self.device
                .begin_command_buffer(
                    slot.cmd,
                    &vk::CommandBufferBeginInfo::default()
                        .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
                )
                .map_err(|e| format!("begin cmd: {e:?}"))?;

            let sub = vk::ImageSubresourceRange::default()
                .aspect_mask(vk::ImageAspectFlags::COLOR)
                .level_count(1)
                .layer_count(1);
            let to_dst = vk::ImageMemoryBarrier::default()
                .image(slot.image)
                .old_layout(vk::ImageLayout::UNDEFINED)
                .new_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
                .src_access_mask(vk::AccessFlags::empty())
                .dst_access_mask(vk::AccessFlags::TRANSFER_WRITE)
                .subresource_range(sub);
            self.device.cmd_pipeline_barrier(
                slot.cmd,
                vk::PipelineStageFlags::TOP_OF_PIPE,
                vk::PipelineStageFlags::TRANSFER,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                &[to_dst],
            );

            // A freshly created export slot starts as uninitialised memory (grey on screen).
            // Clear it before the copy so that whatever the game's texture leaves uncovered
            // (or a failed/partial copy) is black, never garbage (MB-3).
            if reg.is_some() {
                let black = vk::ClearColorValue {
                    float32: [0.0, 0.0, 0.0, if into_aux { 0.0 } else { 1.0 }],
                };
                self.device.cmd_clear_color_image(
                    slot.cmd,
                    slot.image,
                    vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                    &black,
                    &[sub],
                );
                let clear_to_copy = vk::MemoryBarrier::default()
                    .src_access_mask(vk::AccessFlags::TRANSFER_WRITE)
                    .dst_access_mask(vk::AccessFlags::TRANSFER_WRITE);
                self.device.cmd_pipeline_barrier(
                    slot.cmd,
                    vk::PipelineStageFlags::TRANSFER,
                    vk::PipelineStageFlags::TRANSFER,
                    vk::DependencyFlags::empty(),
                    &[clear_to_copy],
                    &[],
                    &[],
                );
            }

            let src_layers = vk::ImageSubresourceLayers::default()
                .aspect_mask(vk::ImageAspectFlags::COLOR)
                .mip_level(0)
                .base_array_layer(src_array_layer)
                .layer_count(1);
            let dst_layers = vk::ImageSubresourceLayers::default()
                .aspect_mask(vk::ImageAspectFlags::COLOR)
                .mip_level(0)
                .base_array_layer(0)
                .layer_count(1);
            let extent = vk::Extent3D {
                width: tex.m_nWidth,
                height: tex.m_nHeight,
                depth: 1,
            };
            if tex.m_nSampleCount > 1 {
                let region = vk::ImageResolve::default()
                    .src_subresource(src_layers)
                    .dst_subresource(dst_layers)
                    .extent(extent);
                self.device.cmd_resolve_image(
                    slot.cmd,
                    src_image,
                    vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                    slot.image,
                    vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                    &[region],
                );
            } else {
                let region = vk::ImageCopy::default()
                    .src_subresource(src_layers)
                    .dst_subresource(dst_layers)
                    .extent(extent);
                self.device.cmd_copy_image(
                    slot.cmd,
                    src_image,
                    vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                    slot.image,
                    vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                    &[region],
                );
            }

            let to_read = vk::ImageMemoryBarrier::default()
                .image(slot.image)
                .old_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
                .new_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)
                .src_access_mask(vk::AccessFlags::TRANSFER_WRITE)
                .dst_access_mask(vk::AccessFlags::MEMORY_READ)
                .subresource_range(sub);
            self.device.cmd_pipeline_barrier(
                slot.cmd,
                vk::PipelineStageFlags::TRANSFER,
                vk::PipelineStageFlags::BOTTOM_OF_PIPE,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                &[to_read],
            );

            self.device
                .end_command_buffer(slot.cmd)
                .map_err(|e| format!("end cmd: {e:?}"))?;

            let cmds = [slot.cmd];
            let sems = [slot.sync_sem];
            let mut submit = vk::SubmitInfo::default().command_buffers(&cmds);
            if self.has_sync_fd_ext && !wait_sync {
                submit = submit.signal_semaphores(&sems);
            }
            self.device
                .queue_submit(self.queue, &[submit], slot.fence)
                .map_err(|e| format!("queue submit: {e:?}"))?;

            let sync_fd = if self.has_sync_fd_ext && !wait_sync {
                let fd_info = vk::SemaphoreGetFdInfoKHR::default()
                    .semaphore(slot.sync_sem)
                    .handle_type(vk::ExternalSemaphoreHandleTypeFlags::SYNC_FD);
                let raw = self
                    .ext_sem_fd
                    .get_semaphore_fd(&fd_info)
                    .map_err(|e| format!("get semaphore sync_fd: {e:?}"))?;
                if raw >= 0 {
                    Some(OwnedFd::from_raw_fd(raw))
                } else {
                    None
                }
            } else {
                None
            };
            if sync_fd.is_none() {
                self.device
                    .wait_for_fences(&[slot.fence], true, 500_000_000)
                    .map_err(|e| format!("wait slot fence without sync_fd: {e:?}"))?;
            }

            Ok(ExportOutcome {
                image_id: slot.image_id,
                register: reg,
                unregisters,
                sync_fd,
            })
        }
    }

    fn acquire_slot(
        &mut self,
        into_aux: bool,
        owner_key: u64,
        width: u32,
        height: u32,
        format: vk::Format,
    ) -> Result<AcquiredSlot, String> {
        self.tick = self.tick.wrapping_add(1).max(1);
        let tick = self.tick;
        let cap = if into_aux {
            MAX_AUX_EXPORT_SLOTS
        } else {
            MAX_EXPORT_SLOTS
        };
        let pool = if into_aux {
            &mut self.aux_slots
        } else {
            &mut self.slots
        };

        let mut best: Option<(usize, u64)> = None;
        for (idx, s) in pool.iter().enumerate() {
            if s.width == width && s.height == height && s.format == format {
                if into_aux && s.owner_key != owner_key {
                    continue;
                }
                // SAFETY: fence belongs to live slot.
                let signaled = unsafe { self.device.get_fence_status(s.fence) }.unwrap_or(false);
                if signaled && (s.owner_key == owner_key || (!into_aux && s.owner_key == u64::MAX))
                {
                    best = Some((idx, s.last_used_tick));
                    break;
                }
                if !into_aux
                    && best.is_none_or(|(_, old_t)| s.last_used_tick < old_t)
                    && s.owner_key != (owner_key ^ 1)
                {
                    best = Some((idx, s.last_used_tick));
                }
            }
        }
        if let Some((idx, _)) = best {
            let slot = &mut pool[idx];
            // SAFETY: ensure prior GPU copy on this pool slot finished before reuse.
            unsafe {
                self.device
                    .wait_for_fences(&[slot.fence], true, 1_000_000_000)
                    .map_err(|e| format!("wait slot fence: {e:?}"))?;
            }
            slot.last_used_tick = tick;
            slot.owner_key = owner_key;
            return Ok((idx, None, Vec::new()));
        }

        let mut unregisters = Vec::new();
        if pool.len() >= cap {
            let lru = pool
                .iter()
                .enumerate()
                .min_by_key(|(_, s)| s.last_used_tick)
                .map(|(i, _)| i)
                .unwrap_or(0);
            let old = pool.swap_remove(lru);
            unregisters.push(UnregisterImageMsg {
                image_id: old.image_id,
            });
            // SAFETY: wait fence before destroying evicted slot resources.
            unsafe {
                let _ = self.device.wait_for_fences(&[old.fence], true, 500_000_000);
                self.device.destroy_fence(old.fence, None);
                self.device.destroy_semaphore(old.sync_sem, None);
                self.device.destroy_image(old.image, None);
                self.device.free_memory(old.memory, None);
            }
        }

        let image_id = self.next_image_id;
        self.next_image_id = self.next_image_id.checked_add(1).unwrap_or(1);
        let (slot, dmabuf_fd) =
            self.create_export_slot(image_id, owner_key, width, height, format, tick)?;
        let msg = RegisterImageMsg {
            image_id,
            width,
            height,
            vk_format: format.as_raw() as u32,
            sample_count: 1,
            drm_modifier: slot.drm_modifier,
            plane_count: 1,
            offsets: [slot.offset, 0, 0, 0],
            strides: [slot.stride, 0, 0, 0],
            mem_size: slot.mem_size,
        };
        let pool = if into_aux {
            &mut self.aux_slots
        } else {
            &mut self.slots
        };
        let idx = pool.len();
        pool.push(slot);
        Ok((idx, Some((msg, dmabuf_fd)), unregisters))
    }

    fn candidate_single_plane_modifiers(&self, format: vk::Format) -> Vec<u64> {
        if !self.has_drm_mod_ext {
            return Vec::new();
        }
        let mut mod_list = vk::DrmFormatModifierPropertiesListEXT::default();
        let mut props2 = vk::FormatProperties2::default().push_next(&mut mod_list);
        // SAFETY: first query fills drm_format_modifier_count cleanly.
        unsafe {
            self.instance.get_physical_device_format_properties2(
                self.physical,
                format,
                &mut props2,
            );
        }
        let count = mod_list.drm_format_modifier_count as usize;
        if count == 0 {
            return Vec::new();
        }
        let mut entries = vec![vk::DrmFormatModifierPropertiesEXT::default(); count];
        let mut mod_list = vk::DrmFormatModifierPropertiesListEXT::default()
            .drm_format_modifier_properties(&mut entries);
        let mut props2 = vk::FormatProperties2::default().push_next(&mut mod_list);
        // SAFETY: entries slice matches queried count.
        unsafe {
            self.instance.get_physical_device_format_properties2(
                self.physical,
                format,
                &mut props2,
            );
        }
        let wanted = vk::FormatFeatureFlags::SAMPLED_IMAGE | vk::FormatFeatureFlags::TRANSFER_DST;
        let mut out: Vec<u64> = entries
            .into_iter()
            .filter(|m| {
                m.drm_format_modifier_plane_count == 1
                    && m.drm_format_modifier_tiling_features.contains(wanted)
            })
            .map(|m| m.drm_format_modifier)
            .collect();
        // Prefer tiled modifiers over LINEAR (0) first for bandwidth, keeping LINEAR as safe fallback.
        out.sort_by_key(|&m| u8::from(m == DRM_FORMAT_MOD_LINEAR));
        out
    }

    fn create_export_slot(
        &self,
        image_id: u64,
        owner_key: u64,
        width: u32,
        height: u32,
        format: vk::Format,
        tick: u64,
    ) -> Result<(ExportSlot, OwnedFd), String> {
        let mods = self.candidate_single_plane_modifiers(format);
        let use_mod_list = !mods.is_empty();
        let mut ext_mem = vk::ExternalMemoryImageCreateInfo::default()
            .handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
        let mut mod_list_info =
            vk::ImageDrmFormatModifierListCreateInfoEXT::default().drm_format_modifiers(&mods);

        let mut info = vk::ImageCreateInfo::default()
            .image_type(vk::ImageType::TYPE_2D)
            .format(format)
            .extent(vk::Extent3D {
                width,
                height,
                depth: 1,
            })
            .mip_levels(1)
            .array_layers(1)
            .samples(vk::SampleCountFlags::TYPE_1)
            .tiling(if use_mod_list {
                vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT
            } else {
                vk::ImageTiling::OPTIMAL
            })
            .usage(vk::ImageUsageFlags::TRANSFER_DST | vk::ImageUsageFlags::SAMPLED)
            .sharing_mode(vk::SharingMode::EXCLUSIVE)
            .initial_layout(vk::ImageLayout::UNDEFINED)
            .push_next(&mut ext_mem);
        if use_mod_list {
            info = info.push_next(&mut mod_list_info);
        }

        // SAFETY: info pointers stay valid across create_image.
        let image = unsafe { self.device.create_image(&info, None) }
            .map_err(|e| format!("create export slot VkImage: {e:?}"))?;

        let cleanup_image = |img: vk::Image| {
            // SAFETY: unbound/failed image owned locally.
            unsafe { self.device.destroy_image(img, None) };
        };

        // SAFETY: image created on live self.device.
        let req = unsafe { self.device.get_image_memory_requirements(image) };
        let mem_type = (0..self.mem_props.memory_type_count)
            .find(|&idx| {
                req.memory_type_bits & (1 << idx) != 0
                    && self.mem_props.memory_types[idx as usize]
                        .property_flags
                        .contains(vk::MemoryPropertyFlags::DEVICE_LOCAL)
            })
            .or_else(|| {
                (0..self.mem_props.memory_type_count)
                    .find(|&idx| req.memory_type_bits & (1 << idx) != 0)
            })
            .ok_or_else(|| {
                cleanup_image(image);
                "no suitable Vulkan memory type for export pool".to_owned()
            })?;

        let mut export_alloc = vk::ExportMemoryAllocateInfo::default()
            .handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
        let mut dedicated = vk::MemoryDedicatedAllocateInfo::default().image(image);
        let alloc_info = vk::MemoryAllocateInfo::default()
            .allocation_size(req.size)
            .memory_type_index(mem_type)
            .push_next(&mut export_alloc)
            .push_next(&mut dedicated);

        // SAFETY: alloc_info structs live on stack during allocate_memory.
        let memory = match unsafe { self.device.allocate_memory(&alloc_info, None) } {
            Ok(mem) => mem,
            Err(e) => {
                cleanup_image(image);
                return Err(format!("allocate export slot memory: {e:?}"));
            }
        };

        // SAFETY: dedicated memory bound at offset 0.
        if let Err(e) = unsafe { self.device.bind_image_memory(image, memory, 0) } {
            unsafe {
                self.device.destroy_image(image, None);
                self.device.free_memory(memory, None);
            }
            return Err(format!("bind export slot image: {e:?}"));
        }

        let free_img_mem = |img: vk::Image, mem: vk::DeviceMemory| {
            // SAFETY: handles are owned locally and not yet added to any slot.
            unsafe {
                self.device.destroy_image(img, None);
                self.device.free_memory(mem, None);
            }
        };

        let drm_modifier = if use_mod_list {
            let mut mod_props = vk::ImageDrmFormatModifierPropertiesEXT::default();
            // SAFETY: image created with VK_IMAGE_TILING_DRM_FORMAT_MODIFIER_EXT.
            if let Err(e) = unsafe {
                self.ext_mod
                    .get_image_drm_format_modifier_properties(image, &mut mod_props)
            } {
                free_img_mem(image, memory);
                return Err(format!("query drm modifier: {e:?}"));
            }
            mod_props.drm_format_modifier
        } else {
            DRM_FORMAT_MOD_INVALID
        };

        let aspect = if use_mod_list {
            vk::ImageAspectFlags::MEMORY_PLANE_0_EXT
        } else {
            vk::ImageAspectFlags::COLOR
        };
        let layout = if use_mod_list {
            // SAFETY: querying memory plane 0 layout on bound DRM modifier image.
            unsafe {
                self.device.get_image_subresource_layout(
                    image,
                    vk::ImageSubresource {
                        aspect_mask: aspect,
                        mip_level: 0,
                        array_layer: 0,
                    },
                )
            }
        } else {
            vk::SubresourceLayout {
                offset: 0,
                size: req.size,
                row_pitch: width as u64 * 4,
                array_pitch: 0,
                depth_pitch: 0,
            }
        };

        // SAFETY: export DMA-BUF fd from export-allocated memory.
        let raw_fd = match unsafe {
            self.ext_mem_fd.get_memory_fd(
                &vk::MemoryGetFdInfoKHR::default()
                    .memory(memory)
                    .handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT),
            )
        } {
            Ok(fd) if fd >= 0 => fd,
            Ok(_) => {
                free_img_mem(image, memory);
                return Err("get_memory_fd returned negative fd".into());
            }
            Err(e) => {
                free_img_mem(image, memory);
                return Err(format!("get_memory_fd DMA_BUF: {e:?}"));
            }
        };
        // SAFETY: Vulkan returned a fresh caller-owned fd.
        let dmabuf_fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };

        // SAFETY: allocate per-slot command buffer, signaled fence, and exportable sync_fd semaphore.
        let cmd = match unsafe {
            self.device.allocate_command_buffers(
                &vk::CommandBufferAllocateInfo::default()
                    .command_pool(self.cmd_pool)
                    .level(vk::CommandBufferLevel::PRIMARY)
                    .command_buffer_count(1),
            )
        } {
            Ok(cmds) => cmds[0],
            Err(e) => {
                free_img_mem(image, memory);
                return Err(format!("alloc slot cmd: {e:?}"));
            }
        };
        let fence = match unsafe {
            self.device.create_fence(
                &vk::FenceCreateInfo::default().flags(vk::FenceCreateFlags::SIGNALED),
                None,
            )
        } {
            Ok(f) => f,
            Err(e) => {
                unsafe { self.device.free_command_buffers(self.cmd_pool, &[cmd]) };
                free_img_mem(image, memory);
                return Err(format!("create slot fence: {e:?}"));
            }
        };

        let mut export_sem = vk::ExportSemaphoreCreateInfo::default()
            .handle_types(vk::ExternalSemaphoreHandleTypeFlags::SYNC_FD);
        let mut sem_info = vk::SemaphoreCreateInfo::default();
        if self.has_sync_fd_ext {
            sem_info = sem_info.push_next(&mut export_sem);
        }
        // SAFETY: sem_info stays valid for create_semaphore.
        let sync_sem = match unsafe { self.device.create_semaphore(&sem_info, None) } {
            Ok(s) => s,
            Err(e) => {
                unsafe {
                    self.device.destroy_fence(fence, None);
                    self.device.free_command_buffers(self.cmd_pool, &[cmd]);
                }
                free_img_mem(image, memory);
                return Err(format!("create sync_fd semaphore: {e:?}"));
            }
        };

        Ok((
            ExportSlot {
                image_id,
                width,
                height,
                format,
                drm_modifier,
                stride: (layout.row_pitch as u32).max(width * 4),
                offset: layout.offset as u32,
                mem_size: req.size,
                last_used_tick: tick,
                owner_key,
                image,
                memory,
                cmd,
                fence,
                sync_sem,
            },
            dmabuf_fd,
        ))
    }
}
