use std::{
    cell::Cell,
    ffi::{c_char, CStr},
    fmt,
    io::Cursor,
    mem,
    os::fd::{AsRawFd, FromRawFd, IntoRawFd, OwnedFd},
    ptr,
    time::{Duration, Instant},
};

use android_activity::{AndroidApp, InputStatus, MainEvent, PollEvent};
use ash::{
    vk::{self, Handle},
    Entry as VulkanEntry,
};
use openxr as xr;
use openxr::sys::Handle as XrHandle;
use snail_core::{
    touch_plus_buttons, ClockDomain, ControllerId, ControllerInputSnapshot, ControllerPoseSample,
    FrameId, HapticPulse, Pose, PoseSample, PoseValidity, ReferenceSpaceGeneration, TimestampNs,
    TrackingSnapshot,
};

mod desktop_layer;
mod goo_layers;
mod overlay_layers;
mod surface_layer;

use crate::{
    synthetic::{
        FrameSelectionTime, PatternColor, PatternRect, SyntheticFrame, SyntheticFrameInput,
        SyntheticPattern, NORMALIZED_EXTENT,
    },
    timespec_parts_to_nanos,
    tracking::{
        canonicalize_invalid_components, component_state, observation_state, pose_changed,
        pose_sample_is_well_formed, reference_change_is_effective, ControllerPoseHold,
        ObservationState,
    },
    DisplayRefresh, FrameOrderError, FrameSequencer, NoOverlay, OverlayClient, OverlayFrameInput,
    OverlayFrameOutput, SessionCommand, SessionLifecycle, SessionSignal,
};

const VIEW_TYPE: xr::ViewConfigurationType = xr::ViewConfigurationType::PRIMARY_STEREO;
const VULKAN_API_VERSION: u32 = vk::make_api_version(0, 1, 1, 0);
const VULKAN_XR_VERSION: xr::Version = xr::Version::new(1, 1, 0);
const STEREO_VIEW_COUNT: usize = 2;
const MAX_SWAPCHAIN_IMAGE_COUNT: usize = 8;
const MAX_CONVERTED_IMAGE_COUNT: usize = MAX_SWAPCHAIN_IMAGE_COUNT + 2;

/// Bounded summary retained when the Quest OpenXR client stops.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BootstrapReport {
    pub runtime_name: String,
    pub runtime_version: String,
    pub view_count: u32,
    pub swapchain_image_count: u32,
    pub session_begins: u64,
    pub session_ends: u64,
    pub frames_waited: u64,
    pub frames_presented: u64,
    pub frames_skipped: u64,
    pub decoded_local_frames_presented: u64,
    pub decoded_startup_gpu_conversions: u64,
    pub decoded_live_gpu_conversions: u64,
    pub decoded_conversion_workspace_reuses: u64,
    pub decoded_output_allocations: u64,
    pub decoded_output_reuses: u64,
    pub decoded_remote_frames_presented: u64,
    /// Successful projection submissions using distinct SBS halves and the
    /// retained rendered-head pose, including explicit texture reuses.
    pub decoded_stereo_projection_frames: u64,
    /// Frames that showed the desktop layer instead of the projection (UX-11).
    pub desktop_frames_presented: u64,
    /// Desktop frames copied into the desktop swapchain.
    pub desktop_copies: u64,
    pub decoded_remote_frames_reused: u64,
    pub decoded_remote_fallback_frames: u64,
    pub first_decoded_remote_frame_id: Option<u64>,
    pub last_decoded_remote_frame_id: Option<u64>,
    pub synthetic_local_frames_presented: u64,
    pub first_synthetic_local_frame_id: Option<u64>,
    pub last_synthetic_local_frame_id: Option<u64>,
    pub synthetic_remote_frames_presented: u64,
    pub synthetic_remote_frames_reused: u64,
    pub first_synthetic_remote_frame_id: Option<u64>,
    pub last_synthetic_remote_frame_id: Option<u64>,
    pub events_lost: u64,
    pub activity_destroyed: bool,
    pub native_time_conversion_available: bool,
    pub native_time_conversion_round_trips: u64,
    pub native_time_round_trip_error_ns: Option<u64>,
    pub native_time_conversion_error: Option<String>,
    pub touch_plus_extension_available: bool,
    pub touch_plus_bindings_suggested: bool,
    pub touch_bindings_suggested: bool,
    pub simple_bindings_suggested: bool,
    pub action_set_attached: bool,
    pub action_syncs: u64,
    pub interaction_profile_changes: u64,
    pub left_interaction_profile: Option<String>,
    pub right_interaction_profile: Option<String>,
    pub left_pose_ever_active: bool,
    pub right_pose_ever_active: bool,
    pub left_touch_grip_ever_active: bool,
    pub right_touch_grip_ever_active: bool,
    pub left_touch_plus_grip_ever_active: bool,
    pub right_touch_plus_grip_ever_active: bool,
    pub tracking_capability_enabled: bool,
    pub tracking_terminal_error: Option<String>,
    pub reference_space_generation: u32,
    pub reference_space_change_events: u64,
    pub reference_space_resets: u64,
    pub tracking_location_attempts: u64,
    pub tracking_location_failures: u64,
    pub tracking_time_conversion_failures: u64,
    pub tracking_snapshots_observed: u64,
    pub tracking_snapshots_published: u64,
    pub tracking_snapshots_replaced: u64,
    pub tracking_publication_contention_drops: u64,
    pub first_observed_time_ns: Option<u64>,
    pub last_observed_time_ns: Option<u64>,
    pub first_pose_time_ns: Option<u64>,
    pub last_pose_time_ns: Option<u64>,
    pub first_target_display_time_ns: Option<u64>,
    pub last_target_display_time_ns: Option<u64>,
    pub tracking_timestamp_regressions: u64,
    pub head_tracked_samples: u64,
    pub head_inferred_samples: u64,
    pub head_invalid_samples: u64,
    pub head_pose_changes: u64,
    pub left_action_active_syncs: u64,
    pub right_action_active_syncs: u64,
    pub left_pose_locations: u64,
    pub left_tracked_samples: u64,
    pub left_inferred_samples: u64,
    pub left_invalid_samples: u64,
    pub left_inactive_samples: u64,
    pub left_pose_changes: u64,
    pub right_pose_locations: u64,
    pub right_tracked_samples: u64,
    pub right_inferred_samples: u64,
    pub right_invalid_samples: u64,
    pub right_inactive_samples: u64,
    pub right_pose_changes: u64,
}

impl BootstrapReport {
    fn new(runtime_name: String, runtime_version: String) -> Self {
        Self {
            runtime_name,
            runtime_version,
            view_count: 0,
            swapchain_image_count: 0,
            session_begins: 0,
            session_ends: 0,
            frames_waited: 0,
            frames_presented: 0,
            frames_skipped: 0,
            decoded_local_frames_presented: 0,
            decoded_startup_gpu_conversions: 0,
            decoded_live_gpu_conversions: 0,
            decoded_conversion_workspace_reuses: 0,
            decoded_output_allocations: 0,
            decoded_output_reuses: 0,
            decoded_remote_frames_presented: 0,
            decoded_stereo_projection_frames: 0,
            desktop_frames_presented: 0,
            desktop_copies: 0,
            decoded_remote_frames_reused: 0,
            decoded_remote_fallback_frames: 0,
            first_decoded_remote_frame_id: None,
            last_decoded_remote_frame_id: None,
            synthetic_local_frames_presented: 0,
            first_synthetic_local_frame_id: None,
            last_synthetic_local_frame_id: None,
            synthetic_remote_frames_presented: 0,
            synthetic_remote_frames_reused: 0,
            first_synthetic_remote_frame_id: None,
            last_synthetic_remote_frame_id: None,
            events_lost: 0,
            activity_destroyed: false,
            native_time_conversion_available: false,
            native_time_conversion_round_trips: 0,
            native_time_round_trip_error_ns: None,
            native_time_conversion_error: None,
            touch_plus_extension_available: false,
            touch_plus_bindings_suggested: false,
            touch_bindings_suggested: false,
            simple_bindings_suggested: false,
            action_set_attached: false,
            action_syncs: 0,
            interaction_profile_changes: 0,
            left_interaction_profile: None,
            right_interaction_profile: None,
            left_pose_ever_active: false,
            right_pose_ever_active: false,
            left_touch_grip_ever_active: false,
            right_touch_grip_ever_active: false,
            left_touch_plus_grip_ever_active: false,
            right_touch_plus_grip_ever_active: false,
            tracking_capability_enabled: false,
            tracking_terminal_error: None,
            reference_space_generation: 0,
            reference_space_change_events: 0,
            reference_space_resets: 0,
            tracking_location_attempts: 0,
            tracking_location_failures: 0,
            tracking_time_conversion_failures: 0,
            tracking_snapshots_observed: 0,
            tracking_snapshots_published: 0,
            tracking_snapshots_replaced: 0,
            tracking_publication_contention_drops: 0,
            first_observed_time_ns: None,
            last_observed_time_ns: None,
            first_pose_time_ns: None,
            last_pose_time_ns: None,
            first_target_display_time_ns: None,
            last_target_display_time_ns: None,
            tracking_timestamp_regressions: 0,
            head_tracked_samples: 0,
            head_inferred_samples: 0,
            head_invalid_samples: 0,
            head_pose_changes: 0,
            left_action_active_syncs: 0,
            right_action_active_syncs: 0,
            left_pose_locations: 0,
            left_tracked_samples: 0,
            left_inferred_samples: 0,
            left_invalid_samples: 0,
            left_inactive_samples: 0,
            left_pose_changes: 0,
            right_pose_locations: 0,
            right_tracked_samples: 0,
            right_inferred_samples: 0,
            right_invalid_samples: 0,
            right_inactive_samples: 0,
            right_pose_changes: 0,
        }
    }
}

/// Failure with a stable initialization/loop stage and native diagnostic text.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BootstrapError {
    pub stage: &'static str,
    pub detail: String,
}

impl BootstrapError {
    fn new(stage: &'static str, detail: impl fmt::Display) -> Self {
        Self {
            stage,
            detail: detail.to_string(),
        }
    }
}

impl fmt::Display for BootstrapError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}: {}", self.stage, self.detail)
    }
}

impl std::error::Error for BootstrapError {}

impl From<FrameOrderError> for BootstrapError {
    fn from(error: FrameOrderError) -> Self {
        Self::new("OpenXR call order", error)
    }
}

/// Outcome returned by the application-owned, nonblocking tracking handoff.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TrackingPublication {
    /// The snapshot occupied an empty one-slot handoff.
    Published,
    /// The snapshot replaced an older unconsumed snapshot.
    Replaced,
    /// The handoff lock was contended; the OpenXR thread did not wait.
    DroppedContention,
    /// No consumer is configured for this run.
    Disabled,
}

/// Read-only Vulkan properties for one Android hardware buffer.
///
/// Raw enum/flag values are retained because a vendor-private decoded format
/// must not be translated by guesswork at this boundary.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AndroidHardwareBufferFormatReport {
    pub allocation_size: u64,
    pub memory_type_bits: u32,
    pub format: i32,
    pub external_format: u64,
    pub format_features: u32,
    pub component_r: i32,
    pub component_g: i32,
    pub component_b: i32,
    pub component_a: i32,
    pub suggested_ycbcr_model: i32,
    pub suggested_ycbcr_range: i32,
    pub suggested_x_chroma_offset: i32,
    pub suggested_y_chroma_offset: i32,
}

/// Successful creation/binding of one imported decoded Android image.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AndroidHardwareBufferImportReport {
    pub format: AndroidHardwareBufferFormatReport,
    pub width: u32,
    pub height: u32,
    pub layers: u32,
    pub image_memory_size: u64,
    pub image_memory_alignment: u64,
    pub image_memory_type_bits: u32,
    pub selected_memory_type_index: u32,
}

/// Result of one real GPU sample from an imported decoded Android image.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AndroidHardwareBufferSampleReport {
    pub import: AndroidHardwareBufferImportReport,
    pub acquire_fence_imported: bool,
    pub release_fence_present: bool,
    pub output_memory_type_index: u32,
    pub converted_memory_type_index: u32,
    pub converted_width: u32,
    pub converted_height: u32,
    pub sample_rgba_bits: [u32; 4],
    pub sample_rgba: [f32; 4],
    pub gpu_elapsed_ns: u64,
}

/// GPU sample report plus the sync-fence ownership returned to Android.
#[derive(Debug)]
pub struct AndroidHardwareBufferSample {
    pub report: AndroidHardwareBufferSampleReport,
    pub release_fence_fd: i32,
}

/// Extents and layer count reported by the owning Android image and buffer.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AndroidHardwareBufferImageInfo {
    pub physical_width: u32,
    pub physical_height: u32,
    pub layers: u32,
    pub visible_width: u32,
    pub visible_height: u32,
}

/// Temporary Android-only view of the OpenXR-selected Vulkan device.
///
/// It exposes only the query needed to qualify decoded native images; Vulkan
/// handles do not cross into portable SnailXR crates.
pub struct AndroidVulkanProbeContext<'context> {
    vulkan: &'context mut VulkanContext,
    live_replacement_safe: bool,
    live_mode: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct ConversionFormatKey {
    format: i32,
    external_format: u64,
    format_features: u32,
    components: [i32; 4],
    model: i32,
    range: i32,
    chroma_offsets: [i32; 2],
}

impl From<AndroidHardwareBufferFormatReport> for ConversionFormatKey {
    fn from(format: AndroidHardwareBufferFormatReport) -> Self {
        Self {
            format: format.format,
            external_format: format.external_format,
            format_features: format.format_features,
            components: [
                format.component_r,
                format.component_g,
                format.component_b,
                format.component_a,
            ],
            model: format.suggested_ycbcr_model,
            range: format.suggested_ycbcr_range,
            chroma_offsets: [
                format.suggested_x_chroma_offset,
                format.suggested_y_chroma_offset,
            ],
        }
    }
}

struct ConversionProgram {
    key: ConversionFormatKey,
    conversion: vk::SamplerYcbcrConversion,
    sampler: vk::Sampler,
    descriptor_set_layout: vk::DescriptorSetLayout,
    pipeline_layout: vk::PipelineLayout,
    pipeline: vk::Pipeline,
    shader: vk::ShaderModule,
}

/// One reusable command/descriptor/readback slot. It is owned by either the
/// context or the sole pending conversion, never both at once.
struct ConversionWorkspace {
    output_buffer: vk::Buffer,
    output_memory: vk::DeviceMemory,
    output_memory_type_index: u32,
    descriptor_pool: vk::DescriptorPool,
    descriptor_set: vk::DescriptorSet,
    command_pool: vk::CommandPool,
    command: vk::CommandBuffer,
}

impl ConversionWorkspace {
    fn take_from(
        resources: &mut ImportedHardwareBufferProbe,
        output_memory_type_index: u32,
    ) -> Self {
        Self {
            output_buffer: mem::replace(&mut resources.output_buffer, vk::Buffer::null()),
            output_memory: mem::replace(&mut resources.output_memory, vk::DeviceMemory::null()),
            output_memory_type_index,
            descriptor_pool: mem::replace(
                &mut resources.descriptor_pool,
                vk::DescriptorPool::null(),
            ),
            descriptor_set: mem::replace(&mut resources.descriptor_set, vk::DescriptorSet::null()),
            command_pool: mem::replace(&mut resources.command_pool, vk::CommandPool::null()),
            command: mem::replace(&mut resources.command, vk::CommandBuffer::null()),
        }
    }

    fn install_into(self, resources: &mut ImportedHardwareBufferProbe) -> u32 {
        resources.output_buffer = self.output_buffer;
        resources.output_memory = self.output_memory;
        resources.descriptor_pool = self.descriptor_pool;
        resources.descriptor_set = self.descriptor_set;
        resources.command_pool = self.command_pool;
        resources.command = self.command;
        self.output_memory_type_index
    }

    unsafe fn destroy(self, device: &ash::Device) {
        // SAFETY: the context waits for device idle before destroying this slot.
        unsafe {
            device.destroy_command_pool(self.command_pool, None);
            device.destroy_descriptor_pool(self.descriptor_pool, None);
            device.destroy_buffer(self.output_buffer, None);
            device.free_memory(self.output_memory, None);
        }
    }
}

impl ConversionProgram {
    fn take_from(resources: &mut ImportedHardwareBufferProbe, key: ConversionFormatKey) -> Self {
        Self {
            key,
            conversion: mem::replace(
                &mut resources.conversion,
                vk::SamplerYcbcrConversion::null(),
            ),
            sampler: mem::replace(&mut resources.sampler, vk::Sampler::null()),
            descriptor_set_layout: mem::replace(
                &mut resources.descriptor_set_layout,
                vk::DescriptorSetLayout::null(),
            ),
            pipeline_layout: mem::replace(
                &mut resources.pipeline_layout,
                vk::PipelineLayout::null(),
            ),
            pipeline: mem::replace(&mut resources.pipeline, vk::Pipeline::null()),
            shader: mem::replace(&mut resources.shader, vk::ShaderModule::null()),
        }
    }

    unsafe fn destroy(self, device: &ash::Device) {
        // SAFETY: the context waits for device idle, and all per-frame descriptor
        // pools and command buffers are destroyed before this program.
        unsafe {
            device.destroy_pipeline(self.pipeline, None);
            device.destroy_shader_module(self.shader, None);
            device.destroy_pipeline_layout(self.pipeline_layout, None);
            device.destroy_descriptor_set_layout(self.descriptor_set_layout, None);
            device.destroy_sampler(self.sampler, None);
            device.destroy_sampler_ycbcr_conversion(self.conversion, None);
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AndroidVulkanLivePhase {
    Tick,
    Shutdown,
}

impl AndroidVulkanProbeContext<'_> {
    /// Queries the Vulkan interpretation of a live borrowed
    /// `AHardwareBuffer`.
    ///
    /// # Safety
    ///
    /// `buffer` must point to a live Android `AHardwareBuffer` for the complete
    /// call. The owner must not release its `AImage` or reader concurrently.
    pub unsafe fn query_hardware_buffer(
        &self,
        buffer: ptr::NonNull<std::ffi::c_void>,
    ) -> Result<AndroidHardwareBufferFormatReport, BootstrapError> {
        let loader = ash::android::external_memory_android_hardware_buffer::Device::new(
            &self.vulkan.instance,
            self.vulkan.device(),
        );
        let mut format = vk::AndroidHardwareBufferFormatPropertiesANDROID::default();
        let mut properties =
            vk::AndroidHardwareBufferPropertiesANDROID::default().push_next(&mut format);
        // SAFETY: guaranteed by the caller; the extension was enabled when the
        // OpenXR-selected device was created.
        unsafe {
            loader.get_android_hardware_buffer_properties(
                buffer.as_ptr().cast::<vk::AHardwareBuffer>(),
                &mut properties,
            )
        }
        .map_err(|error| BootstrapError::new("query Vulkan Android hardware buffer", error))?;

        Ok(AndroidHardwareBufferFormatReport {
            allocation_size: properties.allocation_size,
            memory_type_bits: properties.memory_type_bits,
            format: format.format.as_raw(),
            external_format: format.external_format,
            format_features: format.format_features.as_raw(),
            component_r: format.sampler_ycbcr_conversion_components.r.as_raw(),
            component_g: format.sampler_ycbcr_conversion_components.g.as_raw(),
            component_b: format.sampler_ycbcr_conversion_components.b.as_raw(),
            component_a: format.sampler_ycbcr_conversion_components.a.as_raw(),
            suggested_ycbcr_model: format.suggested_ycbcr_model.as_raw(),
            suggested_ycbcr_range: format.suggested_ycbcr_range.as_raw(),
            suggested_x_chroma_offset: format.suggested_x_chroma_offset.as_raw(),
            suggested_y_chroma_offset: format.suggested_y_chroma_offset.as_raw(),
        })
    }

    /// Imports and samples one external-format image on the GPU, returning a
    /// release sync fence that must accompany the owning `AImage` to Android.
    ///
    /// # Safety
    ///
    /// `buffer` must be a live `AHardwareBuffer`, and the physical extent and
    /// layers in `image` must exactly match its `AHardwareBuffer_Desc`. Its owning
    /// `AImage` and reader must remain alive until this call returns.
    /// `acquire_fence_fd` transfers ownership to this call, including on
    /// failure. A nonnegative returned release fence transfers ownership back
    /// to the caller.
    pub unsafe fn sample_hardware_buffer(
        &mut self,
        buffer: ptr::NonNull<std::ffi::c_void>,
        image: AndroidHardwareBufferImageInfo,
        acquire_fence_fd: i32,
    ) -> Result<AndroidHardwareBufferSample, BootstrapError> {
        // Compatibility path remains explicitly startup-only and synchronous.
        unsafe {
            self.begin_hardware_buffer_sample(buffer, image, acquire_fence_fd)?;
        }
        let fence = self
            .vulkan
            .pending_sample
            .as_ref()
            .expect("submitted sample exists")
            .resources
            .fence;
        let waited = unsafe {
            self.vulkan
                .device()
                .wait_for_fences(&[fence], true, 3_000_000_000)
        };
        if let Err(error) = waited {
            self.cancel_hardware_buffer_sample();
            return Err(BootstrapError::new(
                "wait for Vulkan decoded-image sample",
                error,
            ));
        }
        match self.poll_hardware_buffer_sample() {
            Ok(Some(sample)) => Ok(sample),
            Ok(None) => {
                self.cancel_hardware_buffer_sample();
                Err(BootstrapError::new(
                    "complete Vulkan sample",
                    "fence readiness changed",
                ))
            }
            Err(error) => {
                self.cancel_hardware_buffer_sample();
                Err(error)
            }
        }
    }

    /// Submits one bounded conversion without waiting for GPU completion.
    ///
    /// # Safety
    /// The buffer, image and reader must remain alive until polling returns
    /// `Ok(Some(_))` or blocking cancellation returns. A polling error is not
    /// permission to release them: always cancel first on that path.
    /// Extents must describe this exact AHB. The acquire FD transfers ownership
    /// even when admission fails. Queue access must remain on this context's
    /// thread. Live admission requires the matching startup-prepared program.
    pub unsafe fn begin_hardware_buffer_sample(
        &mut self,
        buffer: ptr::NonNull<std::ffi::c_void>,
        image: AndroidHardwareBufferImageInfo,
        acquire_fence_fd: i32,
    ) -> Result<(), BootstrapError> {
        // SAFETY: forward the unchanged caller buffer/FD ownership contract.
        unsafe {
            self.begin_hardware_buffer_sample_with_projection(buffer, image, acquire_fence_fd, None)
        }
    }

    /// Same import/FD ownership as `begin_hardware_buffer_sample`, with the
    /// exact rendered head carried through the asynchronous conversion.
    /// # Safety
    /// The live buffer, producer dependency and transferred FD must satisfy
    /// `begin_hardware_buffer_sample`'s contract through GPU completion.
    pub unsafe fn begin_hardware_buffer_sample_with_projection(
        &mut self,
        buffer: ptr::NonNull<std::ffi::c_void>,
        image: AndroidHardwareBufferImageInfo,
        acquire_fence_fd: i32,
        projection: Option<crate::DecodedStereoProjection>,
    ) -> Result<(), BootstrapError> {
        let acquire_fence = if acquire_fence_fd >= 0 {
            // SAFETY: ownership is explicitly transferred by the caller.
            Some(unsafe { OwnedFd::from_raw_fd(acquire_fence_fd) })
        } else {
            None
        };
        if projection.is_some()
            && (image.visible_width < 2
                || !image.visible_width.is_multiple_of(2)
                || image.visible_height < 2
                || image.visible_width > i32::MAX as u32
                || image.visible_height > i32::MAX as u32)
        {
            return Err(BootstrapError::new(
                "validate PCVR stereo extent",
                "controlled stereo requires even positive dimensions >= 2",
            ));
        }
        if self.vulkan.pending_sample.is_some() {
            return Err(BootstrapError::new(
                "admit Vulkan conversion",
                "one conversion is already in flight",
            ));
        }
        // SAFETY: forwarded caller invariant; query does not retain the handle.
        let format = unsafe { self.query_hardware_buffer(buffer)? };
        if format.format != vk::Format::UNDEFINED.as_raw() || format.external_format == 0 {
            return Err(BootstrapError::new(
                "validate Vulkan Android external format",
                format!(
                    "expected undefined VkFormat plus nonzero external format, got {} / {}",
                    format.format, format.external_format
                ),
            ));
        }
        let features = vk::FormatFeatureFlags::from_raw(format.format_features);
        if !features.contains(vk::FormatFeatureFlags::SAMPLED_IMAGE) {
            return Err(BootstrapError::new(
                "validate Vulkan Android external format",
                "external format is not sampleable",
            ));
        }
        let format_key = ConversionFormatKey::from(format);
        if self.live_mode {
            let Some(program) = self.vulkan.conversion_program.as_ref() else {
                return Err(BootstrapError::new(
                    "admit live Vulkan conversion",
                    "startup conversion program was not prepared",
                ));
            };
            if program.key != format_key {
                return Err(BootstrapError::new(
                    "admit live Vulkan conversion",
                    format!(
                        "decoded external format differs from prepared startup program: prepared={:?} decoded={:?}",
                        program.key, format_key
                    ),
                ));
            }
            if self.vulkan.conversion_workspace.is_none() {
                return Err(BootstrapError::new(
                    "admit live Vulkan conversion",
                    "the prepared conversion workspace is unavailable",
                ));
            }
            if !self
                .vulkan
                .decoded_frame
                .is_some_and(|frame| frame.extent.width > 0 && frame.extent.height > 0)
            {
                return Err(BootstrapError::new(
                    "admit live Vulkan conversion",
                    "the prepared startup image is unavailable",
                ));
            }
            if image.visible_width == 0
                || image.visible_height == 0
                || image.visible_width > i32::MAX as u32
                || image.visible_height > i32::MAX as u32
            {
                return Err(BootstrapError::new(
                    "admit live Vulkan conversion",
                    "visible extent is invalid for live resize",
                ));
            }
        }
        if image.physical_width == 0
            || image.physical_height == 0
            || image.visible_width == 0
            || image.visible_height == 0
        {
            return Err(BootstrapError::new(
                "validate Vulkan Android hardware buffer dimensions",
                "physical and visible dimensions must be nonzero",
            ));
        }
        if image.visible_width > image.physical_width
            || image.visible_height > image.physical_height
        {
            return Err(BootstrapError::new(
                "validate Vulkan Android hardware buffer dimensions",
                format!(
                    "visible extent {}x{} exceeds physical extent {}x{}",
                    image.visible_width,
                    image.visible_height,
                    image.physical_width,
                    image.physical_height
                ),
            ));
        }
        if image.layers != 1 {
            return Err(BootstrapError::new(
                "validate Vulkan Android hardware buffer layers",
                format!(
                    "the 2D import probe requires exactly one layer, got {}",
                    image.layers
                ),
            ));
        }

        let device = self.vulkan.device().clone();
        let mut resources = ImportedHardwareBufferProbe::new(&device);
        let handle_type = vk::ExternalMemoryHandleTypeFlags::ANDROID_HARDWARE_BUFFER_ANDROID;
        let mut external_memory =
            vk::ExternalMemoryImageCreateInfo::default().handle_types(handle_type);
        let mut external_format =
            vk::ExternalFormatANDROID::default().external_format(format.external_format);
        let image_info = vk::ImageCreateInfo::default()
            .push_next(&mut external_memory)
            .push_next(&mut external_format)
            .image_type(vk::ImageType::TYPE_2D)
            .format(vk::Format::UNDEFINED)
            .extent(vk::Extent3D {
                width: image.physical_width,
                height: image.physical_height,
                depth: 1,
            })
            .mip_levels(1)
            .array_layers(image.layers)
            .samples(vk::SampleCountFlags::TYPE_1)
            .tiling(vk::ImageTiling::OPTIMAL)
            .usage(vk::ImageUsageFlags::SAMPLED)
            .sharing_mode(vk::SharingMode::EXCLUSIVE)
            .initial_layout(vk::ImageLayout::UNDEFINED);
        // SAFETY: pNext values and create info remain live for the call.
        resources.image = unsafe { device.create_image(&image_info, None) }
            .map_err(|error| BootstrapError::new("create imported Vulkan image", error))?;

        // SAFETY: the image belongs to this device and is not yet bound.
        let image_requirements = unsafe { device.get_image_memory_requirements(resources.image) };
        let compatible_memory_types = format.memory_type_bits & image_requirements.memory_type_bits;
        if compatible_memory_types == 0 {
            return Err(BootstrapError::new(
                "select imported Vulkan image memory",
                format!(
                    "AHB bits {:#x} and image bits {:#x} do not intersect",
                    format.memory_type_bits, image_requirements.memory_type_bits
                ),
            ));
        }
        let memory_type_index = compatible_memory_types.trailing_zeros();
        let mut import_info = vk::ImportAndroidHardwareBufferInfoANDROID::default()
            .buffer(buffer.as_ptr().cast::<vk::AHardwareBuffer>());
        let mut dedicated_info = vk::MemoryDedicatedAllocateInfo::default().image(resources.image);
        let allocation_info = vk::MemoryAllocateInfo::default()
            .push_next(&mut import_info)
            .push_next(&mut dedicated_info)
            .allocation_size(format.allocation_size)
            .memory_type_index(memory_type_index);
        // SAFETY: the AHB remains live and the allocation is dedicated to the
        // just-created image as required by the Android external-memory spec.
        resources.memory = unsafe { device.allocate_memory(&allocation_info, None) }
            .map_err(|error| BootstrapError::new("import Android Vulkan memory", error))?;
        // SAFETY: the imported allocation and image belong to this device and
        // have not previously been bound.
        unsafe { device.bind_image_memory(resources.image, resources.memory, 0) }
            .map_err(|error| BootstrapError::new("bind imported Vulkan image", error))?;

        let components = vk::ComponentMapping {
            r: vk::ComponentSwizzle::from_raw(format.component_r),
            g: vk::ComponentSwizzle::from_raw(format.component_g),
            b: vk::ComponentSwizzle::from_raw(format.component_b),
            a: vk::ComponentSwizzle::from_raw(format.component_a),
        };
        if self.vulkan.conversion_program.is_none() {
            let mut conversion_external_format =
                vk::ExternalFormatANDROID::default().external_format(format.external_format);
            let conversion_info = vk::SamplerYcbcrConversionCreateInfo::default()
                .push_next(&mut conversion_external_format)
                .format(vk::Format::UNDEFINED)
                .ycbcr_model(vk::SamplerYcbcrModelConversion::from_raw(
                    format.suggested_ycbcr_model,
                ))
                .ycbcr_range(vk::SamplerYcbcrRange::from_raw(
                    format.suggested_ycbcr_range,
                ))
                .components(components)
                .x_chroma_offset(vk::ChromaLocation::from_raw(
                    format.suggested_x_chroma_offset,
                ))
                .y_chroma_offset(vk::ChromaLocation::from_raw(
                    format.suggested_y_chroma_offset,
                ))
                .chroma_filter(vk::Filter::LINEAR)
                .force_explicit_reconstruction(false);
            // SAFETY: properties came from this exact AHB.
            resources.conversion =
                unsafe { device.create_sampler_ycbcr_conversion(&conversion_info, None) }.map_err(
                    |error| BootstrapError::new("create Vulkan YCbCr conversion", error),
                )?;
        }
        let conversion = self
            .vulkan
            .conversion_program
            .as_ref()
            .map_or(resources.conversion, |program| program.conversion);

        let mut view_conversion = vk::SamplerYcbcrConversionInfo::default().conversion(conversion);
        // Vulkan VUID-VkImageViewCreateInfo-pNext-01970: when SamplerYcbcrConversionInfo
        // is attached, view `components` must be IDENTITY because the conversion owns swizzle.
        let view_info = vk::ImageViewCreateInfo::default()
            .push_next(&mut view_conversion)
            .image(resources.image)
            .view_type(vk::ImageViewType::TYPE_2D)
            .format(vk::Format::UNDEFINED)
            .components(vk::ComponentMapping::default())
            .subresource_range(vk::ImageSubresourceRange {
                aspect_mask: vk::ImageAspectFlags::COLOR,
                base_mip_level: 0,
                level_count: 1,
                base_array_layer: 0,
                layer_count: image.layers,
            });
        // SAFETY: image is bound and conversion matches its external format.
        resources.view = unsafe { device.create_image_view(&view_info, None) }
            .map_err(|error| BootstrapError::new("create imported Vulkan image view", error))?;

        if self.vulkan.conversion_program.is_none() {
            let mut sampler_conversion =
                vk::SamplerYcbcrConversionInfo::default().conversion(resources.conversion);
            let sampler_info = vk::SamplerCreateInfo::default()
                .push_next(&mut sampler_conversion)
                .mag_filter(vk::Filter::LINEAR)
                .min_filter(vk::Filter::LINEAR)
                .mipmap_mode(vk::SamplerMipmapMode::NEAREST)
                .address_mode_u(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                .address_mode_v(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                .address_mode_w(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                .min_lod(0.0)
                .max_lod(0.0);
            resources.sampler = unsafe { device.create_sampler(&sampler_info, None) }
                .map_err(|error| BootstrapError::new("create imported Vulkan sampler", error))?;
        }

        let import = AndroidHardwareBufferImportReport {
            format,
            width: image.physical_width,
            height: image.physical_height,
            layers: image.layers,
            image_memory_size: image_requirements.size,
            image_memory_alignment: image_requirements.alignment,
            image_memory_type_bits: image_requirements.memory_type_bits,
            selected_memory_type_index: memory_type_index,
        };
        let pending = self.submit_imported_image(
            resources,
            import,
            format_key,
            vk::Extent2D {
                width: image.visible_width,
                height: image.visible_height,
            },
            acquire_fence,
        )?;
        let mut pending = pending;
        pending.projection = projection;
        self.vulkan.pending_sample = Some(pending);
        Ok(())
    }

    /// Same import/FD ownership as `begin_hardware_buffer_sample`, for a
    /// desktop frame: it is shown on the desktop layer (UX-11).
    /// # Safety
    /// As `begin_hardware_buffer_sample`.
    pub unsafe fn begin_hardware_buffer_sample_for_desktop(
        &mut self,
        buffer: ptr::NonNull<std::ffi::c_void>,
        image: AndroidHardwareBufferImageInfo,
        acquire_fence_fd: i32,
    ) -> Result<(), BootstrapError> {
        // SAFETY: forward the unchanged caller buffer/FD ownership contract.
        unsafe {
            self.begin_hardware_buffer_sample_with_projection(buffer, image, acquire_fence_fd, None)
        }?;
        if let Some(pending) = self.vulkan.pending_sample.as_mut() {
            pending.desktop = true;
        }
        Ok(())
    }

    /// Zero-wait readiness query. None retains every submitted resource.
    pub fn poll_hardware_buffer_sample(
        &mut self,
    ) -> Result<Option<AndroidHardwareBufferSample>, BootstrapError> {
        self.poll_hardware_buffer_sample_inner(SampleInstallTarget::Startup, None)
    }

    /// Polls live conversion without waiting. `install` must be false for a
    /// stale stream generation; its converted image is then discarded safely.
    pub fn poll_live_hardware_buffer_sample(
        &mut self,
        install: bool,
    ) -> Result<Option<AndroidHardwareBufferSample>, BootstrapError> {
        if install && !self.live_replacement_safe {
            return Ok(None);
        }
        self.poll_hardware_buffer_sample_inner(
            if install {
                SampleInstallTarget::Live
            } else {
                SampleInstallTarget::Discard
            },
            None,
        )
    }

    /// Polls live conversion, waiting up to `timeout` for its Vulkan fence so
    /// fast Adreno conversions can be presented in the same OpenXR frame (`FX-5`).
    pub fn poll_live_hardware_buffer_sample_timeout(
        &mut self,
        install: bool,
        timeout: Duration,
    ) -> Result<Option<AndroidHardwareBufferSample>, BootstrapError> {
        if install && !self.live_replacement_safe {
            return Ok(None);
        }
        self.poll_hardware_buffer_sample_inner(
            if install {
                SampleInstallTarget::Live
            } else {
                SampleInstallTarget::Discard
            },
            Some(timeout),
        )
    }

    /// Whether a completed live conversion can replace the current texture
    /// without exceeding the renderer-fence retirement slots.
    pub fn live_replacement_safe(&self) -> bool {
        self.live_replacement_safe
    }

    /// A full output pool leaves the newest decoder image in the bounded
    /// mailbox until renderer fences make a converted image reusable.
    pub fn can_admit_live_output(&self, width: u32, height: u32) -> bool {
        self.vulkan
            .has_converted_output_capacity(vk::Extent2D { width, height })
    }

    fn poll_hardware_buffer_sample_inner(
        &mut self,
        install: SampleInstallTarget,
        wait_timeout: Option<Duration>,
    ) -> Result<Option<AndroidHardwareBufferSample>, BootstrapError> {
        let Some(pending) = self.vulkan.pending_sample.as_ref() else {
            return Ok(None);
        };
        let ready = match wait_timeout.filter(|timeout| !timeout.is_zero()) {
            Some(timeout) => {
                let timeout_ns = u64::try_from(timeout.as_nanos()).unwrap_or(u64::MAX);
                // SAFETY: submitted fence remains owned by the pending conversion.
                match unsafe {
                    self.vulkan.device().wait_for_fences(
                        &[pending.resources.fence],
                        true,
                        timeout_ns,
                    )
                } {
                    Ok(()) => true,
                    Err(vk::Result::TIMEOUT) => false,
                    Err(error) => {
                        return Err(BootstrapError::new("wait Vulkan decoded conversion", error));
                    }
                }
            }
            None => {
                // SAFETY: submitted fence remains owned by the pending conversion.
                unsafe {
                    self.vulkan
                        .device()
                        .get_fence_status(pending.resources.fence)
                }
                .map_err(|error| BootstrapError::new("poll Vulkan decoded conversion", error))?
            }
        };
        if !ready {
            return Ok(None);
        }
        let mut pending = self
            .vulkan
            .pending_sample
            .take()
            .expect("ready conversion exists");
        pending.resources.completed = true;
        let sample = pending.complete()?;
        let resources = &mut pending.resources;
        if matches!(install, SampleInstallTarget::Startup)
            && self.vulkan.conversion_program.is_none()
        {
            self.vulkan.conversion_program =
                Some(ConversionProgram::take_from(resources, pending.format_key));
            log::info!(
                "M8 immutable Vulkan conversion program prepared at startup: external_format={}",
                pending.format_key.external_format
            );
        }
        debug_assert!(self.vulkan.conversion_workspace.is_none());
        self.vulkan.conversion_workspace = Some(ConversionWorkspace::take_from(
            resources,
            sample.report.output_memory_type_index,
        ));
        let decoded_frame = DecodedFrame {
            image: mem::replace(&mut resources.converted_image, vk::Image::null()),
            memory: mem::replace(&mut resources.converted_memory, vk::DeviceMemory::null()),
            view: mem::replace(&mut resources.converted_view, vk::ImageView::null()),
            allocation_id: pending.converted_allocation_id,
            extent: vk::Extent2D {
                width: sample.report.converted_width,
                height: sample.report.converted_height,
            },
            memory_type_index: sample.report.converted_memory_type_index,
            projection: pending.projection,
            desktop: pending.desktop,
        };
        match install {
            SampleInstallTarget::Startup => {
                self.vulkan.replace_startup_decoded_frame(decoded_frame)
            }
            SampleInstallTarget::Live => self.vulkan.replace_live_decoded_frame(decoded_frame),
            SampleInstallTarget::Discard => self.vulkan.recycle_decoded_frame(decoded_frame),
        }
        Ok(Some(sample))
    }

    /// Blocking exceptional/startup teardown only; never call in a frame loop.
    /// Returns only after submitted GPU work is quiesced (or device loss).
    pub fn cancel_hardware_buffer_sample(&mut self) {
        // The resource guard waits for idle if this conversion is unfinished.
        drop(self.vulkan.pending_sample.take());
    }

    fn submit_imported_image(
        &mut self,
        mut resources: ImportedHardwareBufferProbe,
        import: AndroidHardwareBufferImportReport,
        format_key: ConversionFormatKey,
        converted_extent: vk::Extent2D,
        acquire_fence: Option<OwnedFd>,
    ) -> Result<PendingHardwareBufferSample, BootstrapError> {
        const OUTPUT_BYTES: vk::DeviceSize = 16;
        const SENTINEL: [u32; 4] = [0x7fc0_0001, 0x7fc0_0002, 0x7fc0_0003, 0x7fc0_0004];
        let device = self.vulkan.device().clone();
        let cached_workspace = self.vulkan.conversion_workspace.take();
        let output_memory_type_index = if let Some(workspace) = cached_workspace {
            let memory_type_index = workspace.install_into(&mut resources);
            // SAFETY: the only previous use has completed at its fence and the
            // command buffer must be reset before descriptor updates.
            unsafe {
                device
                    .reset_command_pool(resources.command_pool, vk::CommandPoolResetFlags::empty())
            }
            .map_err(|error| BootstrapError::new("reset Vulkan conversion workspace", error))?;
            self.vulkan.conversion_workspace_reuses =
                self.vulkan.conversion_workspace_reuses.saturating_add(1);
            memory_type_index
        } else {
            if self.live_mode {
                return Err(BootstrapError::new(
                    "admit live Vulkan conversion",
                    "the prepared conversion workspace is unavailable",
                ));
            }
            let buffer_info = vk::BufferCreateInfo::default()
                .size(OUTPUT_BYTES)
                .usage(vk::BufferUsageFlags::STORAGE_BUFFER)
                .sharing_mode(vk::SharingMode::EXCLUSIVE);
            // SAFETY: create info is self-contained for the duration of the call.
            resources.output_buffer =
                unsafe { device.create_buffer(&buffer_info, None) }.map_err(|error| {
                    BootstrapError::new("create Vulkan sample output buffer", error)
                })?;
            let output_requirements =
                unsafe { device.get_buffer_memory_requirements(resources.output_buffer) };
            let memory_properties = unsafe {
                self.vulkan
                    .instance
                    .get_physical_device_memory_properties(self.vulkan.physical_device)
            };
            let memory_type_index = memory_properties.memory_types
                [..memory_properties.memory_type_count as usize]
                .iter()
                .enumerate()
                .find(|(index, memory_type)| {
                    output_requirements.memory_type_bits & (1_u32 << index) != 0
                        && memory_type.property_flags.contains(
                            vk::MemoryPropertyFlags::HOST_VISIBLE
                                | vk::MemoryPropertyFlags::HOST_COHERENT,
                        )
                })
                .and_then(|(index, _)| u32::try_from(index).ok())
                .ok_or_else(|| {
                    BootstrapError::new(
                        "select Vulkan sample output memory",
                        "no host-visible coherent memory type",
                    )
                })?;
            resources.output_memory = unsafe {
                device.allocate_memory(
                    &vk::MemoryAllocateInfo::default()
                        .allocation_size(output_requirements.size)
                        .memory_type_index(memory_type_index),
                    None,
                )
            }
            .map_err(|error| BootstrapError::new("allocate Vulkan sample output memory", error))?;
            unsafe {
                device.bind_buffer_memory(resources.output_buffer, resources.output_memory, 0)
            }
            .map_err(|error| BootstrapError::new("bind Vulkan sample output memory", error))?;
            memory_type_index
        };
        // SAFETY: selected physical device belongs to this Vulkan instance.
        let memory_properties = unsafe {
            self.vulkan
                .instance
                .get_physical_device_memory_properties(self.vulkan.physical_device)
        };
        // SAFETY: coherent host-visible allocation is mapped for its 16-byte payload.
        let mapped = unsafe {
            device.map_memory(
                resources.output_memory,
                0,
                OUTPUT_BYTES,
                vk::MemoryMapFlags::empty(),
            )
        }
        .map_err(|error| BootstrapError::new("map Vulkan sample output memory", error))?;
        // SAFETY: mapping covers exactly four u32 values and is suitably aligned.
        unsafe { ptr::copy_nonoverlapping(SENTINEL.as_ptr(), mapped.cast::<u32>(), 4) };
        // SAFETY: mapping belongs to this allocation and is no longer accessed.
        unsafe { device.unmap_memory(resources.output_memory) };

        let recycled = self
            .vulkan
            .converted_output_pool
            .iter_mut()
            .find(|slot| slot.is_some_and(|frame| frame.extent == converted_extent))
            .and_then(Option::take);
        let (converted_memory_type_index, converted_allocation_id) = if let Some(frame) = recycled {
            resources.converted_image = frame.image;
            resources.converted_memory = frame.memory;
            resources.converted_view = frame.view;
            self.vulkan.converted_output_reuses =
                self.vulkan.converted_output_reuses.saturating_add(1);
            (frame.memory_type_index, frame.allocation_id)
        } else {
            if self.live_mode
                && self.vulkan.converted_output_count >= MAX_CONVERTED_IMAGE_COUNT
                && !self.vulkan.reclaim_stale_pooled_output(converted_extent)
            {
                return Err(BootstrapError::new(
                    "admit converted Vulkan output",
                    "all bounded converted images are in use",
                ));
            }
            let converted_info = vk::ImageCreateInfo::default()
                .image_type(vk::ImageType::TYPE_2D)
                .format(vk::Format::R16G16B16A16_SFLOAT)
                .extent(vk::Extent3D {
                    width: converted_extent.width,
                    height: converted_extent.height,
                    depth: 1,
                })
                .mip_levels(1)
                .array_layers(1)
                .samples(vk::SampleCountFlags::TYPE_1)
                .tiling(vk::ImageTiling::OPTIMAL)
                // SAMPLED: the SSW warp (PR-8) samples it instead of blitting.
                .usage(
                    vk::ImageUsageFlags::STORAGE
                        | vk::ImageUsageFlags::TRANSFER_SRC
                        | vk::ImageUsageFlags::SAMPLED,
                )
                .sharing_mode(vk::SharingMode::EXCLUSIVE)
                .initial_layout(vk::ImageLayout::UNDEFINED);
            resources.converted_image = unsafe { device.create_image(&converted_info, None) }
                .map_err(|error| BootstrapError::new("create converted Vulkan image", error))?;
            let converted_requirements =
                unsafe { device.get_image_memory_requirements(resources.converted_image) };
            let memory_type_index = memory_properties.memory_types
                [..memory_properties.memory_type_count as usize]
                .iter()
                .enumerate()
                .find(|(index, memory_type)| {
                    converted_requirements.memory_type_bits & (1_u32 << index) != 0
                        && memory_type
                            .property_flags
                            .contains(vk::MemoryPropertyFlags::DEVICE_LOCAL)
                })
                .or_else(|| {
                    memory_properties.memory_types[..memory_properties.memory_type_count as usize]
                        .iter()
                        .enumerate()
                        .find(|(index, _)| {
                            converted_requirements.memory_type_bits & (1_u32 << index) != 0
                        })
                })
                .and_then(|(index, _)| u32::try_from(index).ok())
                .ok_or_else(|| {
                    BootstrapError::new(
                        "select converted Vulkan image memory",
                        "no compatible memory type",
                    )
                })?;
            resources.converted_memory = unsafe {
                device.allocate_memory(
                    &vk::MemoryAllocateInfo::default()
                        .allocation_size(converted_requirements.size)
                        .memory_type_index(memory_type_index),
                    None,
                )
            }
            .map_err(|error| {
                BootstrapError::new("allocate converted Vulkan image memory", error)
            })?;
            unsafe {
                device.bind_image_memory(resources.converted_image, resources.converted_memory, 0)
            }
            .map_err(|error| BootstrapError::new("bind converted Vulkan image memory", error))?;
            resources.converted_view = unsafe {
                device.create_image_view(
                    &vk::ImageViewCreateInfo::default()
                        .image(resources.converted_image)
                        .view_type(vk::ImageViewType::TYPE_2D)
                        .format(vk::Format::R16G16B16A16_SFLOAT)
                        .subresource_range(vk::ImageSubresourceRange {
                            aspect_mask: vk::ImageAspectFlags::COLOR,
                            base_mip_level: 0,
                            level_count: 1,
                            base_array_layer: 0,
                            layer_count: 1,
                        }),
                    None,
                )
            }
            .map_err(|error| BootstrapError::new("create converted Vulkan image view", error))?;
            if self.live_mode {
                self.vulkan.converted_output_count += 1;
                self.vulkan.converted_output_allocations =
                    self.vulkan.converted_output_allocations.saturating_add(1);
            }
            self.vulkan.next_decoded_allocation_id =
                self.vulkan.next_decoded_allocation_id.saturating_add(1);
            (memory_type_index, self.vulkan.next_decoded_allocation_id)
        };

        if self.vulkan.conversion_program.is_none() {
            let immutable_samplers = [resources.sampler];
            let bindings = [
                vk::DescriptorSetLayoutBinding::default()
                    .binding(0)
                    .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                    .descriptor_count(1)
                    .stage_flags(vk::ShaderStageFlags::COMPUTE)
                    .immutable_samplers(&immutable_samplers),
                vk::DescriptorSetLayoutBinding::default()
                    .binding(1)
                    .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
                    .descriptor_count(1)
                    .stage_flags(vk::ShaderStageFlags::COMPUTE),
                vk::DescriptorSetLayoutBinding::default()
                    .binding(2)
                    .descriptor_type(vk::DescriptorType::STORAGE_IMAGE)
                    .descriptor_count(1)
                    .stage_flags(vk::ShaderStageFlags::COMPUTE),
            ];
            resources.descriptor_set_layout = unsafe {
                device.create_descriptor_set_layout(
                    &vk::DescriptorSetLayoutCreateInfo::default().bindings(&bindings),
                    None,
                )
            }
            .map_err(|error| {
                BootstrapError::new("create Vulkan sample descriptor layout", error)
            })?;
            let set_layouts = [resources.descriptor_set_layout];
            let push_constant_ranges = [vk::PushConstantRange::default()
                .stage_flags(vk::ShaderStageFlags::COMPUTE)
                .offset(0)
                .size(12)];
            resources.pipeline_layout = unsafe {
                device.create_pipeline_layout(
                    &vk::PipelineLayoutCreateInfo::default()
                        .set_layouts(&set_layouts)
                        .push_constant_ranges(&push_constant_ranges),
                    None,
                )
            }
            .map_err(|error| BootstrapError::new("create Vulkan sample pipeline layout", error))?;

            let shader_words = ash::util::read_spv(&mut Cursor::new(include_bytes!(
                "../shaders/sample_external.comp.spv"
            )))
            .map_err(|error| BootstrapError::new("read embedded Vulkan sample shader", error))?;
            resources.shader = unsafe {
                device.create_shader_module(
                    &vk::ShaderModuleCreateInfo::default().code(&shader_words),
                    None,
                )
            }
            .map_err(|error| BootstrapError::new("create Vulkan sample shader", error))?;
            let stage = vk::PipelineShaderStageCreateInfo::default()
                .stage(vk::ShaderStageFlags::COMPUTE)
                .module(resources.shader)
                .name(c"main");
            let pipeline_info = [vk::ComputePipelineCreateInfo::default()
                .stage(stage)
                .layout(resources.pipeline_layout)];
            resources.pipeline = unsafe {
                device.create_compute_pipelines(vk::PipelineCache::null(), &pipeline_info, None)
            }
            .map_err(|(_, error)| BootstrapError::new("create Vulkan sample pipeline", error))?[0];
        }
        let program = self.vulkan.conversion_program.as_ref();
        let descriptor_set_layout = program.map_or(resources.descriptor_set_layout, |cached| {
            cached.descriptor_set_layout
        });
        let pipeline_layout =
            program.map_or(resources.pipeline_layout, |cached| cached.pipeline_layout);
        let pipeline = program.map_or(resources.pipeline, |cached| cached.pipeline);

        if resources.descriptor_pool == vk::DescriptorPool::null() {
            let pool_sizes = [
                vk::DescriptorPoolSize::default()
                    .ty(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                    .descriptor_count(1),
                vk::DescriptorPoolSize::default()
                    .ty(vk::DescriptorType::STORAGE_BUFFER)
                    .descriptor_count(1),
                vk::DescriptorPoolSize::default()
                    .ty(vk::DescriptorType::STORAGE_IMAGE)
                    .descriptor_count(1),
            ];
            resources.descriptor_pool = unsafe {
                device.create_descriptor_pool(
                    &vk::DescriptorPoolCreateInfo::default()
                        .max_sets(1)
                        .pool_sizes(&pool_sizes),
                    None,
                )
            }
            .map_err(|error| BootstrapError::new("create Vulkan sample descriptor pool", error))?;
            let set_layouts = [descriptor_set_layout];
            resources.descriptor_set = unsafe {
                device.allocate_descriptor_sets(
                    &vk::DescriptorSetAllocateInfo::default()
                        .descriptor_pool(resources.descriptor_pool)
                        .set_layouts(&set_layouts),
                )
            }
            .map_err(|error| BootstrapError::new("allocate Vulkan sample descriptor set", error))?
                [0];
        }
        let image_info = [vk::DescriptorImageInfo::default()
            .image_view(resources.view)
            .image_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)];
        let buffer_info = [vk::DescriptorBufferInfo::default()
            .buffer(resources.output_buffer)
            .offset(0)
            .range(OUTPUT_BYTES)];
        let converted_image_info = [vk::DescriptorImageInfo::default()
            .image_view(resources.converted_view)
            .image_layout(vk::ImageLayout::GENERAL)];
        let writes = [
            vk::WriteDescriptorSet::default()
                .dst_set(resources.descriptor_set)
                .dst_binding(0)
                .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                .image_info(&image_info),
            vk::WriteDescriptorSet::default()
                .dst_set(resources.descriptor_set)
                .dst_binding(1)
                .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
                .buffer_info(&buffer_info),
            vk::WriteDescriptorSet::default()
                .dst_set(resources.descriptor_set)
                .dst_binding(2)
                .descriptor_type(vk::DescriptorType::STORAGE_IMAGE)
                .image_info(&converted_image_info),
        ];
        // SAFETY: all referenced descriptor resources remain live.
        unsafe { device.update_descriptor_sets(&writes, &[]) };

        if resources.command_pool == vk::CommandPool::null() {
            resources.command_pool = unsafe {
                device.create_command_pool(
                    &vk::CommandPoolCreateInfo::default()
                        .queue_family_index(self.vulkan.queue_family_index),
                    None,
                )
            }
            .map_err(|error| BootstrapError::new("create Vulkan sample command pool", error))?;
            resources.command = unsafe {
                device.allocate_command_buffers(
                    &vk::CommandBufferAllocateInfo::default()
                        .command_pool(resources.command_pool)
                        .command_buffer_count(1),
                )
            }
            .map_err(|error| BootstrapError::new("allocate Vulkan sample command", error))?[0];
        }

        // SAFETY: command buffer is initial and all recorded resources remain live.
        unsafe {
            device
                .begin_command_buffer(
                    resources.command,
                    &vk::CommandBufferBeginInfo::default()
                        .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
                )
                .map_err(|error| BootstrapError::new("begin Vulkan sample command", error))?;
            let acquire_barrier = vk::ImageMemoryBarrier::default()
                .src_access_mask(vk::AccessFlags::empty())
                .dst_access_mask(vk::AccessFlags::SHADER_READ)
                .old_layout(vk::ImageLayout::GENERAL)
                .new_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)
                .src_queue_family_index(vk::QUEUE_FAMILY_FOREIGN_EXT)
                .dst_queue_family_index(self.vulkan.queue_family_index)
                .image(resources.image)
                .subresource_range(vk::ImageSubresourceRange {
                    aspect_mask: vk::ImageAspectFlags::COLOR,
                    base_mip_level: 0,
                    level_count: 1,
                    base_array_layer: 0,
                    layer_count: 1,
                });
            let converted_acquire_barrier = vk::ImageMemoryBarrier::default()
                .src_access_mask(vk::AccessFlags::empty())
                .dst_access_mask(vk::AccessFlags::SHADER_WRITE)
                .old_layout(vk::ImageLayout::UNDEFINED)
                .new_layout(vk::ImageLayout::GENERAL)
                .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .image(resources.converted_image)
                .subresource_range(vk::ImageSubresourceRange {
                    aspect_mask: vk::ImageAspectFlags::COLOR,
                    base_mip_level: 0,
                    level_count: 1,
                    base_array_layer: 0,
                    layer_count: 1,
                });
            device.cmd_pipeline_barrier(
                resources.command,
                vk::PipelineStageFlags::TOP_OF_PIPE,
                vk::PipelineStageFlags::COMPUTE_SHADER,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                &[acquire_barrier, converted_acquire_barrier],
            );
            device.cmd_bind_pipeline(resources.command, vk::PipelineBindPoint::COMPUTE, pipeline);
            device.cmd_bind_descriptor_sets(
                resources.command,
                vk::PipelineBindPoint::COMPUTE,
                pipeline_layout,
                0,
                &[resources.descriptor_set],
                &[],
            );
            let source_extent = [
                import.width,
                import.height,
                u32::from(self.vulkan.decoded_output_linear),
            ];
            device.cmd_push_constants(
                resources.command,
                pipeline_layout,
                vk::ShaderStageFlags::COMPUTE,
                0,
                std::slice::from_raw_parts(source_extent.as_ptr().cast::<u8>(), 12),
            );
            device.cmd_dispatch(
                resources.command,
                converted_extent.width.div_ceil(8),
                converted_extent.height.div_ceil(8),
                1,
            );
            let output_barrier = vk::BufferMemoryBarrier::default()
                .src_access_mask(vk::AccessFlags::SHADER_WRITE)
                .dst_access_mask(vk::AccessFlags::HOST_READ)
                .buffer(resources.output_buffer)
                .offset(0)
                .size(OUTPUT_BYTES);
            let release_barrier = vk::ImageMemoryBarrier::default()
                .src_access_mask(vk::AccessFlags::SHADER_READ)
                .dst_access_mask(vk::AccessFlags::empty())
                .old_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)
                .new_layout(vk::ImageLayout::GENERAL)
                .src_queue_family_index(self.vulkan.queue_family_index)
                .dst_queue_family_index(vk::QUEUE_FAMILY_FOREIGN_EXT)
                .image(resources.image)
                .subresource_range(acquire_barrier.subresource_range);
            let converted_release_barrier = vk::ImageMemoryBarrier::default()
                .src_access_mask(vk::AccessFlags::SHADER_WRITE)
                .dst_access_mask(vk::AccessFlags::TRANSFER_READ)
                .old_layout(vk::ImageLayout::GENERAL)
                .new_layout(vk::ImageLayout::TRANSFER_SRC_OPTIMAL)
                .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .image(resources.converted_image)
                .subresource_range(converted_acquire_barrier.subresource_range);
            device.cmd_pipeline_barrier(
                resources.command,
                vk::PipelineStageFlags::COMPUTE_SHADER,
                vk::PipelineStageFlags::HOST
                    | vk::PipelineStageFlags::TRANSFER
                    | vk::PipelineStageFlags::BOTTOM_OF_PIPE,
                vk::DependencyFlags::empty(),
                &[],
                &[output_barrier],
                &[release_barrier, converted_release_barrier],
            );
            device
                .end_command_buffer(resources.command)
                .map_err(|error| BootstrapError::new("end Vulkan sample command", error))?;
        }

        if let Some(fd) = acquire_fence.as_ref() {
            // SAFETY: default semaphore create info is valid.
            resources.acquire_semaphore =
                unsafe { device.create_semaphore(&vk::SemaphoreCreateInfo::default(), None) }
                    .map_err(|error| {
                        BootstrapError::new("create Vulkan acquire semaphore", error)
                    })?;
            let loader =
                ash::khr::external_semaphore_fd::Device::new(&self.vulkan.instance, &device);
            let import_info = vk::ImportSemaphoreFdInfoKHR::default()
                .semaphore(resources.acquire_semaphore)
                .flags(vk::SemaphoreImportFlags::TEMPORARY)
                .handle_type(vk::ExternalSemaphoreHandleTypeFlags::SYNC_FD)
                .fd(fd.as_raw_fd());
            // SAFETY: caller transferred a live sync-fence FD; successful
            // import transfers its ownership to Vulkan.
            unsafe { loader.import_semaphore_fd(&import_info) }
                .map_err(|error| BootstrapError::new("import Vulkan acquire sync fence", error))?;
            let _ = acquire_fence
                .expect("acquire fence remains present after successful import")
                .into_raw_fd();
        }

        let mut export_info = vk::ExportSemaphoreCreateInfo::default()
            .handle_types(vk::ExternalSemaphoreHandleTypeFlags::SYNC_FD);
        // SAFETY: export info remains live for the call.
        resources.release_semaphore = unsafe {
            device.create_semaphore(
                &vk::SemaphoreCreateInfo::default().push_next(&mut export_info),
                None,
            )
        }
        .map_err(|error| BootstrapError::new("create Vulkan release semaphore", error))?;
        // SAFETY: default fence create info is valid.
        resources.fence = unsafe { device.create_fence(&vk::FenceCreateInfo::default(), None) }
            .map_err(|error| BootstrapError::new("create Vulkan sample fence", error))?;

        let commands = [resources.command];
        let wait_semaphores = [resources.acquire_semaphore];
        let wait_stages = [vk::PipelineStageFlags::COMPUTE_SHADER];
        let signal_semaphores = [resources.release_semaphore];
        let mut submit = vk::SubmitInfo::default()
            .command_buffers(&commands)
            .signal_semaphores(&signal_semaphores);
        if resources.acquire_semaphore != vk::Semaphore::null() {
            submit = submit
                .wait_semaphores(&wait_semaphores)
                .wait_dst_stage_mask(&wait_stages);
        }
        let started = Instant::now();
        // SAFETY: queue is externally synchronized by this one-shot startup
        // hook, and all submitted resources remain live through fence wait.
        unsafe { device.queue_submit(self.vulkan.queue, &[submit], resources.fence) }
            .map_err(|error| BootstrapError::new("submit Vulkan decoded-image sample", error))?;
        resources.submitted = true;
        let semaphore_loader =
            ash::khr::external_semaphore_fd::Device::new(&self.vulkan.instance, &device);
        // SAFETY: semaphore was created exportable and was submitted for signal.
        let release_fence_result = unsafe {
            semaphore_loader.get_semaphore_fd(
                &vk::SemaphoreGetFdInfoKHR::default()
                    .semaphore(resources.release_semaphore)
                    .handle_type(vk::ExternalSemaphoreHandleTypeFlags::SYNC_FD),
            )
        }
        .map(|release_fence_fd| {
            if release_fence_fd >= 0 {
                // SAFETY: Vulkan transferred ownership of the exported sync FD.
                Some(unsafe { OwnedFd::from_raw_fd(release_fence_fd) })
            } else {
                None
            }
        })
        .map_err(|error| BootstrapError::new("export Vulkan release sync fence", error));
        let acquire_fence_imported = resources.acquire_semaphore != vk::Semaphore::null();
        Ok(PendingHardwareBufferSample {
            resources,
            release_fence: release_fence_result,
            started,
            format_key,
            converted_allocation_id,
            projection: None,
            desktop: false,
            report: AndroidHardwareBufferSampleReport {
                import,
                acquire_fence_imported,
                release_fence_present: false,
                output_memory_type_index,
                converted_memory_type_index,
                converted_width: converted_extent.width,
                converted_height: converted_extent.height,
                sample_rgba_bits: [0; 4],
                sample_rgba: [0.0; 4],
                gpu_elapsed_ns: 0,
            },
        })
    }
}

#[derive(Clone, Copy)]
enum SampleInstallTarget {
    Startup,
    Live,
    Discard,
}

struct PendingHardwareBufferSample {
    resources: ImportedHardwareBufferProbe,
    release_fence: Result<Option<OwnedFd>, BootstrapError>,
    started: Instant,
    format_key: ConversionFormatKey,
    converted_allocation_id: u64,
    report: AndroidHardwareBufferSampleReport,
    projection: Option<crate::DecodedStereoProjection>,
    desktop: bool,
}

impl PendingHardwareBufferSample {
    fn complete(&mut self) -> Result<AndroidHardwareBufferSample, BootstrapError> {
        const OUTPUT_BYTES: vk::DeviceSize = 16;
        const SENTINEL: [u32; 4] = [0x7fc0_0001, 0x7fc0_0002, 0x7fc0_0003, 0x7fc0_0004];
        let resources = &self.resources;
        let device = &resources.device;
        let release_fence = mem::replace(&mut self.release_fence, Ok(None))?;

        // SAFETY: coherent allocation is no longer written by the completed GPU work.
        let mapped = unsafe {
            device.map_memory(
                resources.output_memory,
                0,
                OUTPUT_BYTES,
                vk::MemoryMapFlags::empty(),
            )
        }
        .map_err(|error| BootstrapError::new("map completed Vulkan sample output", error))?;
        let mut sample_rgba_bits = [0_u32; 4];
        // SAFETY: mapping covers four u32 values and destination is valid.
        unsafe {
            ptr::copy_nonoverlapping(mapped.cast::<u32>(), sample_rgba_bits.as_mut_ptr(), 4);
            device.unmap_memory(resources.output_memory);
        }
        if sample_rgba_bits == SENTINEL {
            return Err(BootstrapError::new(
                "validate Vulkan decoded-image sample",
                "compute shader did not overwrite the output sentinel",
            ));
        }
        let sample_rgba = sample_rgba_bits.map(f32::from_bits);
        // Hardware YCbCr conversion can produce a small out-of-gamut RGB
        // value before the RGBA8 storage image clamps it. Keep the sentinel,
        // finiteness and broad corruption bounds, but do not latch off live
        // video merely because an ordinary pixel slightly overshoots [0, 1].
        if !crate::plausible_raw_converted_sample(sample_rgba) {
            return Err(BootstrapError::new(
                "validate Vulkan decoded-image sample",
                format!("sample components are outside finite conversion bounds: {sample_rgba:?}"),
            ));
        }

        let release_fence_present = release_fence.is_some();
        let release_fence_fd = release_fence.map_or(-1, IntoRawFd::into_raw_fd);
        Ok(AndroidHardwareBufferSample {
            report: AndroidHardwareBufferSampleReport {
                release_fence_present,
                sample_rgba_bits,
                sample_rgba,
                gpu_elapsed_ns: u64::try_from(self.started.elapsed().as_nanos())
                    .unwrap_or(u64::MAX),
                ..self.report
            },
            release_fence_fd,
        })
    }
}

struct ImportedHardwareBufferProbe {
    submitted: bool,
    completed: bool,
    device: ash::Device,
    image: vk::Image,
    memory: vk::DeviceMemory,
    conversion: vk::SamplerYcbcrConversion,
    view: vk::ImageView,
    sampler: vk::Sampler,
    output_buffer: vk::Buffer,
    output_memory: vk::DeviceMemory,
    converted_image: vk::Image,
    converted_memory: vk::DeviceMemory,
    converted_view: vk::ImageView,
    descriptor_set_layout: vk::DescriptorSetLayout,
    descriptor_pool: vk::DescriptorPool,
    descriptor_set: vk::DescriptorSet,
    pipeline_layout: vk::PipelineLayout,
    pipeline: vk::Pipeline,
    shader: vk::ShaderModule,
    command_pool: vk::CommandPool,
    command: vk::CommandBuffer,
    acquire_semaphore: vk::Semaphore,
    release_semaphore: vk::Semaphore,
    fence: vk::Fence,
}

impl ImportedHardwareBufferProbe {
    fn new(device: &ash::Device) -> Self {
        Self {
            submitted: false,
            completed: false,
            device: device.clone(),
            image: vk::Image::null(),
            memory: vk::DeviceMemory::null(),
            conversion: vk::SamplerYcbcrConversion::null(),
            view: vk::ImageView::null(),
            sampler: vk::Sampler::null(),
            output_buffer: vk::Buffer::null(),
            output_memory: vk::DeviceMemory::null(),
            converted_image: vk::Image::null(),
            converted_memory: vk::DeviceMemory::null(),
            converted_view: vk::ImageView::null(),
            descriptor_set_layout: vk::DescriptorSetLayout::null(),
            descriptor_pool: vk::DescriptorPool::null(),
            descriptor_set: vk::DescriptorSet::null(),
            pipeline_layout: vk::PipelineLayout::null(),
            pipeline: vk::Pipeline::null(),
            shader: vk::ShaderModule::null(),
            command_pool: vk::CommandPool::null(),
            command: vk::CommandBuffer::null(),
            acquire_semaphore: vk::Semaphore::null(),
            release_semaphore: vk::Semaphore::null(),
            fence: vk::Fence::null(),
        }
    }
}

impl Drop for ImportedHardwareBufferProbe {
    fn drop(&mut self) {
        if self.submitted && !self.completed {
            // SAFETY: exceptional teardown cannot destroy in-flight resources.
            // This guard is never reached by a normal not-ready poll.
            retire_device_work(&self.device);
        }
        // SAFETY: all non-null handles were created by this device. Reverse
        // dependency order keeps conversion alive through view/sampler use and
        // keeps imported memory alive until after image destruction.
        unsafe {
            if self.fence != vk::Fence::null() {
                self.device.destroy_fence(self.fence, None);
            }
            if self.release_semaphore != vk::Semaphore::null() {
                self.device.destroy_semaphore(self.release_semaphore, None);
            }
            if self.acquire_semaphore != vk::Semaphore::null() {
                self.device.destroy_semaphore(self.acquire_semaphore, None);
            }
            if self.command_pool != vk::CommandPool::null() {
                self.device.destroy_command_pool(self.command_pool, None);
            }
            if self.pipeline != vk::Pipeline::null() {
                self.device.destroy_pipeline(self.pipeline, None);
            }
            if self.shader != vk::ShaderModule::null() {
                self.device.destroy_shader_module(self.shader, None);
            }
            if self.pipeline_layout != vk::PipelineLayout::null() {
                self.device
                    .destroy_pipeline_layout(self.pipeline_layout, None);
            }
            if self.descriptor_pool != vk::DescriptorPool::null() {
                self.device
                    .destroy_descriptor_pool(self.descriptor_pool, None);
            }
            if self.descriptor_set_layout != vk::DescriptorSetLayout::null() {
                self.device
                    .destroy_descriptor_set_layout(self.descriptor_set_layout, None);
            }
            if self.output_buffer != vk::Buffer::null() {
                self.device.destroy_buffer(self.output_buffer, None);
            }
            if self.output_memory != vk::DeviceMemory::null() {
                self.device.free_memory(self.output_memory, None);
            }
            if self.converted_view != vk::ImageView::null() {
                self.device.destroy_image_view(self.converted_view, None);
            }
            if self.converted_image != vk::Image::null() {
                self.device.destroy_image(self.converted_image, None);
            }
            if self.converted_memory != vk::DeviceMemory::null() {
                self.device.free_memory(self.converted_memory, None);
            }
            if self.sampler != vk::Sampler::null() {
                self.device.destroy_sampler(self.sampler, None);
            }
            if self.view != vk::ImageView::null() {
                self.device.destroy_image_view(self.view, None);
            }
            if self.conversion != vk::SamplerYcbcrConversion::null() {
                self.device
                    .destroy_sampler_ycbcr_conversion(self.conversion, None);
            }
            if self.image != vk::Image::null() {
                self.device.destroy_image(self.image, None);
            }
            if self.memory != vk::DeviceMemory::null() {
                self.device.free_memory(self.memory, None);
            }
        }
    }
}

/// Exceptional teardown cannot continue destroying submitted resources when
/// the driver neither confirms idle nor reports device loss. Fail process-fatal
/// rather than let the caller return an AImage still being sampled by the GPU.
fn retire_device_work(device: &ash::Device) {
    // SAFETY: the device is live; callers serialize queue access during teardown.
    match unsafe { device.device_wait_idle() } {
        Ok(()) | Err(vk::Result::ERROR_DEVICE_LOST) => {}
        Err(error) => {
            log::error!("GPU resource retirement could not establish safety: {error:?}");
            std::process::abort();
        }
    }
}

/// Runs the Quest presentation loop without publishing tracking remotely.
pub fn run_android(app: AndroidApp) -> Result<BootstrapReport, BootstrapError> {
    run_android_with_tracking(app, |_| TrackingPublication::Disabled)
}

/// Runs the Quest presentation loop with an application-owned nonblocking
/// tracking publisher.
pub fn run_android_with_tracking<F>(
    app: AndroidApp,
    publish_tracking: F,
) -> Result<BootstrapReport, BootstrapError>
where
    F: FnMut(TrackingSnapshot) -> TrackingPublication,
{
    run_android_with_tracking_and_synthetic(app, publish_tracking, |_| SyntheticFrameInput::Local)
}

/// Runs tracking plus an application-owned nonblocking synthetic-frame
/// selector. The selector receives only headset monotonic time and returns no
/// protocol, socket, or native runtime handle.
pub fn run_android_with_tracking_and_synthetic<F, G>(
    app: AndroidApp,
    publish_tracking: F,
    select_synthetic: G,
) -> Result<BootstrapReport, BootstrapError>
where
    F: FnMut(TrackingSnapshot) -> TrackingPublication,
    G: FnMut(FrameSelectionTime) -> SyntheticFrameInput,
{
    run_android_inner(
        app,
        publish_tracking,
        select_synthetic,
        None::<fn(&mut AndroidVulkanProbeContext<'_>)>,
        |_, _| {},
    )
}

/// Runs the normal Quest loop and invokes one bounded startup hook after the
/// OpenXR-selected Vulkan device exists.
///
/// The hook is intended for M8 native-image qualification. It runs once before
/// the OpenXR session/frame loop and must not retain the borrowed context.
pub fn run_android_with_tracking_and_synthetic_and_vulkan_probe<F, G, H>(
    app: AndroidApp,
    publish_tracking: F,
    select_synthetic: G,
    probe_vulkan: H,
) -> Result<BootstrapReport, BootstrapError>
where
    F: FnMut(TrackingSnapshot) -> TrackingPublication,
    G: FnMut(FrameSelectionTime) -> SyntheticFrameInput,
    H: FnOnce(&mut AndroidVulkanProbeContext<'_>),
{
    run_android_inner(
        app,
        publish_tracking,
        select_synthetic,
        Some(probe_vulkan),
        |_, _| {},
    )
}

/// Adds a Vulkan-owner-thread hook outside an active OpenXR frame. The hook
/// must never wait during `Tick`; `Shutdown` may quiesce exceptional work.
pub fn run_android_with_tracking_synthetic_and_live_vulkan<F, G, H, L>(
    app: AndroidApp,
    mut publish_tracking: F,
    select_synthetic: G,
    probe_vulkan: H,
    live_vulkan: L,
) -> Result<BootstrapReport, BootstrapError>
where
    F: FnMut(TrackingSnapshot) -> TrackingPublication,
    G: FnMut(FrameSelectionTime) -> SyntheticFrameInput,
    H: FnOnce(&mut AndroidVulkanProbeContext<'_>),
    L: FnMut(AndroidVulkanLivePhase, &mut AndroidVulkanProbeContext<'_>),
{
    run_android_inner_with_controls(
        app,
        move |snapshot, _| publish_tracking(snapshot),
        || None,
        select_synthetic,
        Some(probe_vulkan),
        live_vulkan,
        NoOverlay,
    )
}

/// Live PCVR variant exposing controller digital/capacitive/analog state and
/// nonblocking OpenXR haptic output polling on the main frame loop.
///
/// `overlay` draws application quad layers over the projection (the menu) and
/// decides which controller input reaches `publish_tracking`; pass
/// [`NoOverlay`] to forward everything unchanged.
#[allow(clippy::too_many_arguments)]
static ANDROID_ENTRY: std::sync::OnceLock<Result<xr::Entry, String>> = std::sync::OnceLock::new();

fn load_android_entry() -> Result<xr::Entry, BootstrapError> {
    // Keep the loaded OpenXR loader alive for the process lifetime so
    // pre-flight extension checks never dlclose() it and lose
    // xrInitializeLoaderKHR state before run_android_with_pcvr_controls().
    let cached = ANDROID_ENTRY.get_or_init(|| {
        // SAFETY: Gradle packages the Khronos loader AAR under the standard library
        // name. That loader defines the OpenXR entry points required by `Entry`.
        let entry =
            unsafe { xr::Entry::load() }.map_err(|error| format!("load OpenXR loader: {error}"))?;
        entry
            .initialize_android_loader()
            .map_err(|error| format!("initialize Android OpenXR loader: {error}"))?;
        Ok(entry)
    });
    match cached {
        Ok(entry) => Ok(entry.clone()),
        Err(error) => Err(BootstrapError::new("load OpenXR loader", error.clone())),
    }
}

/// Whether this OpenXR runtime advertises `XR_KHR_android_surface_swapchain`
/// (required for `DESKTOP_LAYER_V1`). Safe to call before starting a session.
pub fn android_surface_swapchain_supported() -> bool {
    match load_android_entry().and_then(|entry| {
        entry
            .enumerate_extensions()
            .map_err(|error| BootstrapError::new("enumerate OpenXR extensions", error))
    }) {
        Ok(available) => {
            log::info!(
                "OpenXR pre-check: XR_KHR_android_surface_swapchain={}",
                available.khr_android_surface_swapchain
            );
            available.khr_android_surface_swapchain
        }
        Err(error) => {
            log::warn!("OpenXR pre-check for XR_KHR_android_surface_swapchain failed: {error}");
            false
        }
    }
}

pub fn run_android_with_pcvr_controls<F, P, G, H, L, O>(
    app: AndroidApp,
    publish_tracking: F,
    poll_haptic: P,
    select_synthetic: G,
    probe_vulkan: H,
    live_vulkan: L,
    overlay: O,
) -> Result<BootstrapReport, BootstrapError>
where
    F: FnMut(TrackingSnapshot, [Option<ControllerInputSnapshot>; 2]) -> TrackingPublication,
    P: FnMut() -> Option<HapticPulse>,
    G: FnMut(FrameSelectionTime) -> SyntheticFrameInput,
    H: FnOnce(&mut AndroidVulkanProbeContext<'_>),
    L: FnMut(AndroidVulkanLivePhase, &mut AndroidVulkanProbeContext<'_>),
    O: OverlayClient,
{
    run_android_inner_with_controls(
        app,
        publish_tracking,
        poll_haptic,
        select_synthetic,
        Some(probe_vulkan),
        live_vulkan,
        overlay,
    )
}

fn run_android_inner<F, G, H, L>(
    app: AndroidApp,
    mut publish_tracking: F,
    select_synthetic: G,
    probe_vulkan: Option<H>,
    live_vulkan: L,
) -> Result<BootstrapReport, BootstrapError>
where
    F: FnMut(TrackingSnapshot) -> TrackingPublication,
    G: FnMut(FrameSelectionTime) -> SyntheticFrameInput,
    H: FnOnce(&mut AndroidVulkanProbeContext<'_>),
    L: FnMut(AndroidVulkanLivePhase, &mut AndroidVulkanProbeContext<'_>),
{
    run_android_inner_with_controls(
        app,
        move |snapshot, _| publish_tracking(snapshot),
        || None,
        select_synthetic,
        probe_vulkan,
        live_vulkan,
        NoOverlay,
    )
}

#[allow(clippy::too_many_arguments)]
fn run_android_inner_with_controls<F, P, G, H, L, O>(
    app: AndroidApp,
    mut publish_tracking: F,
    mut poll_haptic: P,
    mut select_synthetic: G,
    probe_vulkan: Option<H>,
    mut live_vulkan: L,
    mut overlay: O,
) -> Result<BootstrapReport, BootstrapError>
where
    F: FnMut(TrackingSnapshot, [Option<ControllerInputSnapshot>; 2]) -> TrackingPublication,
    P: FnMut() -> Option<HapticPulse>,
    G: FnMut(FrameSelectionTime) -> SyntheticFrameInput,
    H: FnOnce(&mut AndroidVulkanProbeContext<'_>),
    L: FnMut(AndroidVulkanLivePhase, &mut AndroidVulkanProbeContext<'_>),
    O: OverlayClient,
{
    let entry = load_android_entry()?;

    let available = entry
        .enumerate_extensions()
        .map_err(|error| BootstrapError::new("enumerate OpenXR extensions", error))?;
    if !available.khr_android_create_instance {
        return Err(BootstrapError::new(
            "validate OpenXR extensions",
            "XR_KHR_android_create_instance is unavailable",
        ));
    }
    if !available.khr_vulkan_enable2 {
        return Err(BootstrapError::new(
            "validate OpenXR extensions",
            "XR_KHR_vulkan_enable2 is unavailable",
        ));
    }

    let mut extensions = xr::ExtensionSet::default();
    extensions.khr_android_create_instance = true;
    extensions.khr_vulkan_enable2 = true;
    extensions.khr_convert_timespec_time = available.khr_convert_timespec_time;
    extensions.meta_touch_controller_plus = available.meta_touch_controller_plus;
    extensions.fb_display_refresh_rate = available.fb_display_refresh_rate;
    extensions.khr_composition_layer_cylinder = available.khr_composition_layer_cylinder;
    extensions.khr_composition_layer_color_scale_bias =
        available.khr_composition_layer_color_scale_bias;
    extensions.khr_android_surface_swapchain = available.khr_android_surface_swapchain;

    let instance = create_android_instance(&entry, &app, &extensions)?;
    let properties = instance
        .properties()
        .map_err(|error| BootstrapError::new("query OpenXR runtime", error))?;
    let mut report = BootstrapReport::new(
        properties.runtime_name,
        properties.runtime_version.to_string(),
    );
    report.native_time_conversion_available = available.khr_convert_timespec_time;
    report.touch_plus_extension_available = available.meta_touch_controller_plus;
    log::info!(
        "OpenXR runtime={} version={}",
        report.runtime_name,
        report.runtime_version
    );
    if report.native_time_conversion_available {
        match probe_native_time_conversion(&instance) {
            Ok(probe) => {
                report.native_time_conversion_round_trips = 1;
                report.native_time_round_trip_error_ns = Some(probe.round_trip_error_ns);
                log::info!(
                    "M6 native time probe succeeded: monotonic_ns={} xr_time={} round_trip_error_ns={}",
                    probe.monotonic_ns,
                    probe.xr_time.as_nanos(),
                    probe.round_trip_error_ns
                );
            }
            Err(error) => {
                log::error!("M6 native time probe failed: {error}");
                report.native_time_conversion_error = Some(error.to_string());
            }
        }
    } else {
        let detail = "XR_KHR_convert_timespec_time is unavailable".to_owned();
        log::error!("M6 native time probe failed: {detail}");
        report.native_time_conversion_error = Some(detail);
    }
    report.tracking_capability_enabled = report.native_time_conversion_round_trips == 1
        && report.native_time_conversion_error.is_none();

    let system = instance
        .system(xr::FormFactor::HEAD_MOUNTED_DISPLAY)
        .map_err(|error| BootstrapError::new("select head-mounted OpenXR system", error))?;
    let blend_mode = select_blend_mode(&instance, system)?;
    let views = instance
        .enumerate_view_configuration_views(system, VIEW_TYPE)
        .map_err(|error| BootstrapError::new("enumerate stereo views", error))?;
    if views.len() != STEREO_VIEW_COUNT {
        return Err(BootstrapError::new(
            "validate stereo views",
            format!(
                "runtime returned {} views; M5 requires exactly {STEREO_VIEW_COUNT}",
                views.len()
            ),
        ));
    }
    report.view_count = u32::try_from(views.len())
        .map_err(|_| BootstrapError::new("validate stereo views", "view count exceeds u32"))?;

    let mut vulkan = VulkanContext::create(&instance, system, probe_vulkan.is_some())?;
    if let Some(probe_vulkan) = probe_vulkan {
        probe_vulkan(&mut AndroidVulkanProbeContext {
            vulkan: &mut vulkan,
            live_replacement_safe: true,
            live_mode: false,
        });
    }
    report.decoded_startup_gpu_conversions = u64::from(vulkan.decoded_frame.is_some());
    wait_for_activity_ready(&app)?;
    let (session, mut frame_waiter, mut frame_stream) = create_session(&instance, system, &vulkan)?;
    let supported_spaces = session.enumerate_reference_spaces().unwrap_or_default();
    let tracking_space_type = if supported_spaces.contains(&xr::ReferenceSpaceType::STAGE) {
        xr::ReferenceSpaceType::STAGE
    } else {
        xr::ReferenceSpaceType::LOCAL
    };
    let local_space = session
        .create_reference_space(tracking_space_type, xr::Posef::IDENTITY)
        .map_err(|error| BootstrapError::new("create OpenXR tracking space", error))?;
    log::info!("OpenXR tracking reference space: {tracking_space_type:?}");
    let view_space = session
        .create_reference_space(xr::ReferenceSpaceType::VIEW, xr::Posef::IDENTITY)
        .map_err(|error| BootstrapError::new("create OpenXR view space", error))?;
    let mut action_probe = ActionProbe::create(&instance, &session, &mut report)?;
    let mut tracking_observer = TrackingObserver::new();

    let dimensions = recommended_dimensions(&views);
    log::info!(
        "OpenXR view configuration: views={} recommended_eye={}x{} view0_rec={}x{} view0_max={}x{} view1_rec={}x{} view1_max={}x{}",
        views.len(),
        dimensions.width,
        dimensions.height,
        views[0].recommended_image_rect_width,
        views[0].recommended_image_rect_height,
        views[0].max_image_rect_width,
        views[0].max_image_rect_height,
        views[1].recommended_image_rect_width,
        views[1].recommended_image_rect_height,
        views[1].max_image_rect_width,
        views[1].max_image_rect_height,
    );
    let format = select_swapchain_format(&session)?;
    vulkan.decoded_output_linear = matches!(
        format,
        vk::Format::R8G8B8A8_SRGB | vk::Format::B8G8R8A8_SRGB
    );
    let mut swapchain_usage = xr::SwapchainUsageFlags::COLOR_ATTACHMENT;
    let mut decoded_blit_filter = vk::Filter::LINEAR;
    if vulkan.decoded_frame.is_some() {
        decoded_blit_filter = vulkan.validate_decoded_blit(format)?;
        swapchain_usage |= xr::SwapchainUsageFlags::TRANSFER_DST;
    }
    let mut swapchain = session
        .create_swapchain(&xr::SwapchainCreateInfo {
            create_flags: xr::SwapchainCreateFlags::EMPTY,
            usage_flags: swapchain_usage,
            format: format.as_raw() as u32,
            sample_count: 1,
            width: dimensions.width,
            height: dimensions.height,
            face_count: 1,
            array_size: report.view_count,
            mip_count: 1,
        })
        .map_err(|error| BootstrapError::new("create OpenXR swapchain", error))?;
    let images = swapchain
        .enumerate_images()
        .map_err(|error| BootstrapError::new("enumerate OpenXR swapchain images", error))?;
    report.swapchain_image_count = u32::try_from(images.len())
        .map_err(|_| BootstrapError::new("validate OpenXR swapchain", "image count exceeds u32"))?;
    if images.is_empty() {
        return Err(BootstrapError::new(
            "validate OpenXR swapchain",
            "runtime returned no swapchain images",
        ));
    }
    if images.len() > MAX_SWAPCHAIN_IMAGE_COUNT {
        return Err(BootstrapError::new(
            "validate OpenXR swapchain",
            format!(
                "runtime returned {} images; M5 retains at most {MAX_SWAPCHAIN_IMAGE_COUNT}",
                images.len()
            ),
        ));
    }
    let vulkan_images = images
        .into_iter()
        .map(vk::Image::from_raw)
        .collect::<Vec<_>>();
    let mut renderer = SyntheticRenderer::create(
        vulkan.device(),
        vulkan.queue,
        vulkan.queue_family_index,
        format,
        dimensions,
        report.view_count,
        &vulkan_images,
        decoded_blit_filter,
    )?;
    if report.view_count == 2 {
        // SSW (PR-8): the mesh warp for refreshes without a new real frame.
        // Without it the stream still works; repeats are plain blits.
        // SAFETY: the instance, physical device and device belong to
        // `vulkan`, and the swapchain images outlive the renderer.
        let program = unsafe {
            let properties = vulkan
                .instance
                .get_physical_device_properties(vulkan.physical_device);
            let valid_bits = vulkan
                .instance
                .get_physical_device_queue_family_properties(vulkan.physical_device)
                .get(vulkan.queue_family_index as usize)
                .map_or(0, |family| family.timestamp_valid_bits);
            crate::ssw_warp::SswWarpProgram::new(
                vulkan.device(),
                &vulkan
                    .instance
                    .get_physical_device_memory_properties(vulkan.physical_device),
                format,
                dimensions,
                &vulkan_images,
                decoded_blit_filter,
                (valid_bits > 0).then_some((properties.limits.timestamp_period, valid_bits)),
            )
        };
        match program {
            Ok(program) => {
                log::info!("SSW warp ready: {program:?}");
                renderer.ssw_warp = Some(program);
            }
            Err(error) => log::warn!("SSW warp unavailable, repeats stay blits: {error}"),
        }
    }
    let max_layer_count = instance
        .system_properties(system)
        .map(|properties| properties.graphics_properties.max_layer_count.max(1) as usize)
        .unwrap_or(16);
    let mut layer_limit_warned = false;
    let overlay_specs = overlay.layer_specs();
    let mut overlay_layers =
        overlay_layers::OverlayLayers::create(&session, &vulkan, format, &overlay_specs)?;
    let goo_specs = overlay.goo_layer_specs();
    let mut goo_layers = goo_layers::GooLayers::create(&session, &vulkan, format, &goo_specs);
    let mut overlay_output = OverlayFrameOutput::default();
    let mut desktop_layer =
        desktop_layer::DesktopLayer::create(&vulkan, format, decoded_blit_filter)?;
    let cylinder_available = available.khr_composition_layer_cylinder;
    let fade_available = available.khr_composition_layer_color_scale_bias;
    let surface_swapchain_available = available.khr_android_surface_swapchain;
    log::info!(
        "UX-11 desktop layer: cylinder={cylinder_available} fade={fade_available} surface_swapchain={surface_swapchain_available}"
    );
    let application_vm = app.vm_as_ptr();
    let mut surface_layer: Option<surface_layer::SurfaceLayer> = None;
    // A refused size is not retried every frame.
    let mut surface_layer_refused: Option<(u32, u32)> = None;
    let mut presenting_desktop = false;
    let mut presentation_changed_at = Instant::now();
    let mut desktop_anchor: Option<crate::RigidPose> = None;
    let mut last_tracking_generation = ReferenceSpaceGeneration::INITIAL;
    let mut display_refresh = if available.fb_display_refresh_rate {
        query_display_refresh(&session)
    } else {
        log::info!(
            "XR_FB_display_refresh_rate is unavailable: refresh rate stays at the runtime default"
        );
        DisplayRefresh::default()
    };

    let mut lifecycle = SessionLifecycle::new();
    let mut sequence = FrameSequencer::new();
    let mut event_storage = xr::EventDataBuffer::new();
    let activity_destroyed = Cell::new(false);
    let mut invalid_view_state_logged = false;
    let mut session_focused = false;
    // VISIBLE or FOCUSED: the app is still on screen (VISIBLE = Meta Horizon
    // system menu open on top), so head tracking keeps flowing to the PC.
    let mut session_visible = false;
    let mut last_remote_synthetic = None;
    let mut last_decoded_remote_frame_id = None;

    let loop_result = (|| -> Result<(), BootstrapError> {
        'application: loop {
            let timeout = if lifecycle.is_running() {
                Some(Duration::ZERO)
            } else {
                Some(Duration::from_millis(50))
            };
            app.poll_events(timeout, |event| {
                if let PollEvent::Main(event) = event {
                    match event {
                        MainEvent::InputAvailable => drain_android_input(&app),
                        MainEvent::Destroy => activity_destroyed.set(true),
                        _ => {}
                    }
                }
            });
            if activity_destroyed.get() {
                report.activity_destroyed = true;
                if lifecycle.is_running() {
                    let _ = session.request_exit();
                }
                sequence.reset_for_session_teardown();
                break;
            }

            while let Some(event) = instance
                .poll_event(&mut event_storage)
                .map_err(|error| BootstrapError::new("poll OpenXR event", error))?
            {
                use xr::Event;
                match event {
                    Event::SessionStateChanged(event) => {
                        let state = event.state();
                        log::info!("OpenXR session state={state:?}");
                        session_focused = state == xr::SessionState::FOCUSED;
                        session_visible = session_focused || state == xr::SessionState::VISIBLE;
                        let signal = map_session_state(state);
                        match lifecycle.apply(signal) {
                            SessionCommand::Begin => {
                                session.begin(VIEW_TYPE).map_err(|error| {
                                    BootstrapError::new("begin OpenXR session", error)
                                })?;
                                tracking_observer.on_session_begin(&mut report)?;
                                invalid_view_state_logged = false;
                                report.session_begins = report.session_begins.saturating_add(1);
                            }
                            SessionCommand::End => {
                                session.end().map_err(|error| {
                                    BootstrapError::new("end OpenXR session", error)
                                })?;
                                report.session_ends = report.session_ends.saturating_add(1);
                                sequence.reset_for_session_teardown();
                                action_probe.on_session_end();
                                last_remote_synthetic = None;
                            }
                            SessionCommand::Exit => break 'application,
                            SessionCommand::None => {}
                        }
                    }
                    Event::DisplayRefreshRateChangedFB(event) => {
                        let hz = event.to_display_refresh_rate();
                        log::info!(
                            "OpenXR display refresh rate {} Hz -> {hz} Hz",
                            event.from_display_refresh_rate()
                        );
                        display_refresh.current_hz = hz;
                    }
                    Event::InstanceLossPending(_) => break 'application,
                    Event::EventsLost(event) => {
                        report.events_lost = report
                            .events_lost
                            .saturating_add(u64::from(event.lost_event_count()));
                    }
                    Event::InteractionProfileChanged(_) => {
                        report.interaction_profile_changes =
                            report.interaction_profile_changes.saturating_add(1);
                        action_probe.request_profile_refresh();
                    }
                    Event::ReferenceSpaceChangePending(event)
                        if event.reference_space_type() == tracking_space_type =>
                    {
                        tracking_observer
                            .on_reference_space_change(event.change_time(), &mut report);
                    }
                    _ => {}
                }
            }

            renderer.poll_completed_decoded_sources()?;
            vulkan.retire_unused_live_frames(
                &renderer.decoded_source_revisions,
                desktop_layer.in_flight_revision()?,
            );
            let replacement_safe = vulkan.has_live_retirement_capacity();
            live_vulkan(
                AndroidVulkanLivePhase::Tick,
                &mut AndroidVulkanProbeContext {
                    vulkan: &mut vulkan,
                    live_replacement_safe: replacement_safe,
                    live_mode: true,
                },
            );
            report.decoded_live_gpu_conversions = vulkan.live_decoded_revision;
            report.decoded_conversion_workspace_reuses = vulkan.conversion_workspace_reuses;
            report.decoded_output_allocations = vulkan.converted_output_allocations;
            report.decoded_output_reuses = vulkan.converted_output_reuses;

            if !lifecycle.is_running() {
                continue;
            }

            let frame_focused = if session_focused {
                action_probe.synchronize(&instance, &session, &mut report)?
            } else {
                false
            };
            if frame_focused {
                for _ in 0..4 {
                    let Some(pulse) = poll_haptic() else {
                        break;
                    };
                    action_probe.apply_haptic(&session, pulse);
                }
            } else {
                // Discard haptics queued while the system menu is open so they
                // do not burst out on refocus.
                for _ in 0..32 {
                    if poll_haptic().is_none() {
                        break;
                    }
                }
            }

            let frame = frame_waiter
                .wait()
                .map_err(|error| BootstrapError::new("wait OpenXR frame", error))?;
            sequence.wait_frame()?;
            report.frames_waited = report.frames_waited.saturating_add(1);

            frame_stream
                .begin()
                .map_err(|error| BootstrapError::new("begin OpenXR frame", error))?;
            sequence.begin_frame()?;

            // Raw controller input goes through the overlay first: while the
            // menu is open (or B is being held for it) it decides what reaches
            // the PC. Without overlay layers the input is forwarded unchanged.
            let raw_inputs = if frame_focused {
                action_probe.read_controller_inputs(&session)
            } else {
                [None; 2]
            };
            overlay_output.quads.clear();
            overlay_output.goo.clear();
            overlay_output.foreground_goo.clear();
            overlay_output.foreground_quads.clear();
            overlay_output.haptics.clear();
            overlay_output.forwarded_inputs = raw_inputs;
            overlay_output.request_refresh_hz = None;
            overlay_output.desktop_recenter = false;
            overlay_output.surface_layer = None;
            let current_generation =
                tracking_observer.generation_at(frame.predicted_display_time, &mut report)?;
            if current_generation != last_tracking_generation {
                last_tracking_generation = current_generation;
                desktop_anchor = None;
            }
            let current_desktop_shape = if presenting_desktop {
                let mut layout = overlay_output.desktop_layout;
                layout.curved &= cylinder_available;
                desktop_anchor
                    .zip(desktop_layer.ready())
                    .map(|(anchor, (_, extent))| {
                        crate::desktop_shape(anchor, layout, [extent.width, extent.height])
                    })
            } else {
                None
            };
            if !overlay_specs.is_empty() || !goo_specs.is_empty() {
                let head = locate_head(&view_space, &local_space, frame.predicted_display_time);
                let (aim, grip) = if frame_focused {
                    (
                        action_probe.locate_aims(
                            &session,
                            &local_space,
                            frame.predicted_display_time,
                        ),
                        action_probe.locate_grips(
                            &session,
                            &local_space,
                            frame.predicted_display_time,
                        ),
                    )
                } else {
                    ([None; 2], [None; 2])
                };
                let input = OverlayFrameInput {
                    display_time: headset_monotonic_now()?,
                    reference_space_generation: current_generation,
                    focused: frame_focused,
                    head,
                    aim,
                    grip,
                    inputs: raw_inputs,
                    display_refresh,
                    desktop_shape: current_desktop_shape,
                    goo_available: goo_layers.available(),
                    opacity_available: fade_available,
                };
                overlay.frame(&input, &mut overlay_output);
                if let Some(requested) = overlay_output.request_refresh_hz {
                    request_display_refresh(&session, &mut display_refresh, requested);
                }
                // Keep the native video layer the client asked for.
                let wanted = overlay_output
                    .surface_layer
                    .filter(|_| surface_swapchain_available)
                    .map(|request| (request.width, request.height));
                let current = surface_layer
                    .as_ref()
                    .map(|layer| (layer.width, layer.height));
                if current.is_some() && wanted != current {
                    // Stop the decoder first so AMediaCodec releases the
                    // ANativeWindow before xrDestroySwapchain tears down its Surface.
                    overlay.surface_layer_destroyed();
                    surface_layer = None;
                    log::info!("SnailXR surface layer destroyed");
                }
                if let Some((width, height)) = wanted {
                    if surface_layer.is_none() && surface_layer_refused != Some((width, height)) {
                        match surface_layer::SurfaceLayer::create(
                            &instance,
                            &session,
                            application_vm,
                            width,
                            height,
                        ) {
                            Ok(layer) => {
                                log::info!("SnailXR surface layer created: {width}x{height}");
                                overlay.surface_layer_created(layer.window(), width, height);
                                surface_layer = Some(layer);
                                surface_layer_refused = None;
                            }
                            Err(error) => {
                                log::error!("SnailXR surface layer unavailable: {error}");
                                surface_layer_refused = Some((width, height));
                                overlay.surface_layer_destroyed();
                            }
                        }
                    }
                } else {
                    surface_layer_refused = None;
                }
                if frame_focused {
                    for pulse in overlay_output.haptics.iter().take(4) {
                        action_probe.apply_haptic(&session, *pulse);
                    }
                }
            }

            // Not gated on focus: without fresh tracking the PC drops every
            // video frame as late and the stream freezes behind the system menu.
            // Still gated on `should_render`: when the app is hidden or fully
            // occluded we do not present frames and do not need to stream.
            if report.tracking_capability_enabled && session_visible && frame.should_render {
                report.tracking_location_attempts =
                    report.tracking_location_attempts.saturating_add(1);
                match action_probe.locate_tracking(
                    &instance,
                    &local_space,
                    &view_space,
                    frame.predicted_display_time,
                    current_generation,
                    frame_focused,
                ) {
                    Ok(snapshot) => {
                        tracking_observer.observe(snapshot, &mut report);
                        match publish_tracking(snapshot, overlay_output.forwarded_inputs) {
                            TrackingPublication::Published => {
                                report.tracking_snapshots_published =
                                    report.tracking_snapshots_published.saturating_add(1);
                            }
                            TrackingPublication::Replaced => {
                                report.tracking_snapshots_published =
                                    report.tracking_snapshots_published.saturating_add(1);
                                report.tracking_snapshots_replaced =
                                    report.tracking_snapshots_replaced.saturating_add(1);
                            }
                            TrackingPublication::DroppedContention => {
                                report.tracking_publication_contention_drops = report
                                    .tracking_publication_contention_drops
                                    .saturating_add(1);
                            }
                            TrackingPublication::Disabled => {}
                        }
                    }
                    Err(error) => {
                        if error.stage.contains("time") || error.stage.contains("CLOCK_MONOTONIC") {
                            report.tracking_time_conversion_failures =
                                report.tracking_time_conversion_failures.saturating_add(1);
                        } else {
                            report.tracking_location_failures =
                                report.tracking_location_failures.saturating_add(1);
                        }
                        report.tracking_capability_enabled = false;
                        report.tracking_terminal_error = Some(error.to_string());
                        log::error!(
                            "M6 local tracking disabled while M5 presentation continues: {error}"
                        );
                    }
                }
            }

            if !frame.should_render {
                frame_stream
                    .end(frame.predicted_display_time, blend_mode, &[])
                    .map_err(|error| BootstrapError::new("end empty OpenXR frame", error))?;
                sequence.end_frame_without_image()?;
                report.frames_skipped = report.frames_skipped.saturating_add(1);
                continue;
            }

            let (view_state, located_views) = session
                .locate_views(VIEW_TYPE, frame.predicted_display_time, &local_space)
                .map_err(|error| BootstrapError::new("locate OpenXR stereo views", error))?;
            if located_views.len() != views.len() {
                frame_stream
                    .end(frame.predicted_display_time, blend_mode, &[])
                    .map_err(|error| BootstrapError::new("end invalid-view OpenXR frame", error))?;
                sequence.end_frame_without_image()?;
                return Err(BootstrapError::new(
                    "validate located OpenXR views",
                    format!(
                        "expected {} views, received {}",
                        views.len(),
                        located_views.len()
                    ),
                ));
            }
            static LOG_PANEL_FOV: std::sync::Once = std::sync::Once::new();
            LOG_PANEL_FOV.call_once(|| {
                if located_views.len() >= 2 {
                    log::info!(
                        "Quest OpenXR panel FOV: left={:?} right={:?}",
                        located_views[0].fov,
                        located_views[1].fov
                    );
                }
            });
            let view_pose_valid = view_state.contains(xr::ViewStateFlags::ORIENTATION_VALID)
                && view_state.contains(xr::ViewStateFlags::POSITION_VALID);
            if !view_pose_valid {
                if !invalid_view_state_logged {
                    log::warn!(
                    "OpenXR stereo view pose is temporarily invalid ({view_state:?}); skipping frame"
                );
                    invalid_view_state_logged = true;
                }
                frame_stream
                    .end(frame.predicted_display_time, blend_mode, &[])
                    .map_err(|error| BootstrapError::new("end invalid-pose OpenXR frame", error))?;
                sequence.end_frame_without_image()?;
                report.frames_skipped = report.frames_skipped.saturating_add(1);
                continue;
            }

            // The native producer/GPU can complete while xrWaitFrame paces us.
            // Poll again without waiting, before selecting this frame's source
            // or acquiring any swapchain image. Keep exact token/fence ownership
            // and recompute retirement capacity; never replace an in-use image.
            renderer.poll_completed_decoded_sources()?;
            vulkan.retire_unused_live_frames(
                &renderer.decoded_source_revisions,
                desktop_layer.in_flight_revision()?,
            );
            let replacement_safe = vulkan.has_live_retirement_capacity();
            live_vulkan(
                AndroidVulkanLivePhase::Tick,
                &mut AndroidVulkanProbeContext {
                    vulkan: &mut vulkan,
                    live_replacement_safe: replacement_safe,
                    live_mode: true,
                },
            );
            report.decoded_live_gpu_conversions = vulkan.live_decoded_revision;
            report.decoded_conversion_workspace_reuses = vulkan.conversion_workspace_reuses;
            report.decoded_output_allocations = vulkan.converted_output_allocations;
            report.decoded_output_reuses = vulkan.converted_output_reuses;

            let selection_time = headset_monotonic_now()?;
            let selected = select_synthetic(FrameSelectionTime {
                now: selection_time,
                predicted_display: xr_time_to_headset_timestamp(
                    &instance,
                    frame.predicted_display_time,
                )
                .ok(),
                reference_space_generation: current_generation.get(),
            });
            let mut decoded_remote_frame_id = None;
            let mut ssw_warp = None;
            let (synthetic_frame, remote_reused) = match selected {
                SyntheticFrameInput::Remote(frame)
                    if frame.source_time.domain() == ClockDomain::Pc =>
                {
                    last_remote_synthetic = Some(frame);
                    (frame, false)
                }
                SyntheticFrameInput::ReuseRemote => match last_remote_synthetic {
                    Some(frame) => (frame, true),
                    None => (
                        SyntheticFrame::new(
                            FrameId::new(report.frames_waited.saturating_sub(1)),
                            selection_time,
                        ),
                        false,
                    ),
                },
                SyntheticFrameInput::DecodedRemote { frame_id, warp } => {
                    last_remote_synthetic = None;
                    decoded_remote_frame_id = Some(frame_id);
                    ssw_warp = warp;
                    (
                        SyntheticFrame::new(FrameId::new(frame_id), selection_time),
                        last_decoded_remote_frame_id == Some(frame_id),
                    )
                }
                SyntheticFrameInput::Remote(_) | SyntheticFrameInput::Local => {
                    last_remote_synthetic = None;
                    (
                        SyntheticFrame::new(
                            FrameId::new(report.frames_waited.saturating_sub(1)),
                            selection_time,
                        ),
                        false,
                    )
                }
            };

            let remote_decoded = decoded_remote_frame_id.and(vulkan.live_decoded_frame);
            // `vulkan.decoded_frame` (startup H.264 testsrc2 fixture) only warms up
            // the immutable YCbCr Vulkan conversion program; never present its color
            // bars as an idle/disconnected backdrop. Fall through to the clean dark
            // clear in `SyntheticRenderer::submit(..., draw_pattern = false)`.
            let decoded = remote_decoded.map(|(revision, frame)| (frame, revision));
            // Desktop frames (UX-11) go to their own layer; the screen stays
            // up between frames while the desktop stream is active and falls
            // back to projection when immersive content or disconnect arrives.
            let desktop_now = decoded.is_some_and(|(frame, _)| frame.desktop);
            if desktop_now != presenting_desktop {
                presenting_desktop = desktop_now;
                presentation_changed_at = Instant::now();
                desktop_anchor = None;
                log::info!(
                    "UX-11 now showing {}",
                    if desktop_now {
                        "the desktop"
                    } else {
                        "immersive content"
                    }
                );
            }
            let fade = (fade_available && presentation_changed_at.elapsed() < crate::DESKTOP_FADE)
                .then(|| crate::fade_scale(presentation_changed_at.elapsed()));
            // The content the PC sends (projection or desktop screen) takes
            // the switch fade and the brightness of Settings together.
            let brightness = overlay_output.brightness;
            let content_scale = fade_available
                .then(|| fade.unwrap_or(1.0) * brightness.scale())
                .filter(|scale| *scale < 1.0 - 1e-4);
            let color_scale_bias =
                content_scale.map(|scale| scale_bias([scale, scale, scale, 1.0]));
            let fade_next = color_scale_bias.as_ref().map_or(ptr::null(), |bias| {
                (bias as *const xr::sys::CompositionLayerColorScaleBiasKHR).cast()
            });

            if presenting_desktop {
                if let Some((frame, revision)) = decoded.filter(|(frame, _)| frame.desktop) {
                    desktop_layer.present(&session, frame, revision)?;
                }
                if desktop_anchor.is_none() || overlay_output.desktop_recenter {
                    if let Some(head) =
                        locate_head(&view_space, &local_space, frame.predicted_display_time)
                    {
                        desktop_anchor = Some(overlay.desktop_anchor(head));
                    }
                }
                // Draw the «Gota» layers whose scene changed, then upload
                // changed overlay content (only when its revision moved), and
                // compose every quad whose layer has released an image.
                goo_layers.draw(&mut overlay, &overlay_output.goo)?;
                goo_layers.draw(&mut overlay, &overlay_output.foreground_goo)?;
                let goo_quads = goo_layers.quads(&local_space, &overlay_output.goo);
                let fg_goo_quads = goo_layers.quads(&local_space, &overlay_output.foreground_goo);
                for quad in overlay_output
                    .quads
                    .iter()
                    .chain(&overlay_output.foreground_quads)
                {
                    let uploaded = overlay_layers.uploaded_revision(quad.layer);
                    if let Some(image) = overlay.latest_image(quad.layer, uploaded) {
                        overlay_layers.upload(quad.layer, &image)?;
                    }
                }
                let submittable_quads: Vec<crate::OverlayQuad> = overlay_output
                    .quads
                    .iter()
                    .copied()
                    .filter(|quad| {
                        crate::quad_should_submit(quad, overlay_layers.len(), fade_available)
                            && overlay_layers.is_ready(quad.layer)
                    })
                    .collect();
                let submittable_fg_quads: Vec<crate::OverlayQuad> = overlay_output
                    .foreground_quads
                    .iter()
                    .copied()
                    .filter(|quad| {
                        crate::quad_should_submit(quad, overlay_layers.len(), fade_available)
                            && overlay_layers.is_ready(quad.layer)
                    })
                    .collect();
                let quad_biases: Vec<Option<xr::sys::CompositionLayerColorScaleBiasKHR>> =
                    submittable_quads
                        .iter()
                        .map(|quad| quad_color_scale_bias(quad, fade_available))
                        .collect();
                let fg_quad_biases: Vec<Option<xr::sys::CompositionLayerColorScaleBiasKHR>> =
                    submittable_fg_quads
                        .iter()
                        .map(|quad| quad_color_scale_bias(quad, fade_available))
                        .collect();
                let quads = prepare_overlay_quads(
                    &submittable_quads,
                    &overlay_layers,
                    &overlay_specs,
                    &local_space,
                    &quad_biases,
                );
                let fg_quads = prepare_overlay_quads(
                    &submittable_fg_quads,
                    &overlay_layers,
                    &overlay_specs,
                    &local_space,
                    &fg_quad_biases,
                );
                let mut layout = overlay_output.desktop_layout;
                layout.curved &= cylinder_available;
                let shape = desktop_anchor.zip(desktop_layer.ready()).map(
                    |(anchor, (swapchain, extent))| {
                        let sub_image = xr::SwapchainSubImage::new()
                            .swapchain(swapchain)
                            .image_array_index(0)
                            .image_rect(xr::Rect2Di {
                                offset: xr::Offset2Di { x: 0, y: 0 },
                                extent: xr::Extent2Di {
                                    width: extent.width as i32,
                                    height: extent.height as i32,
                                },
                            });
                        (
                            crate::desktop_shape(anchor, layout, [extent.width, extent.height]),
                            sub_image,
                        )
                    },
                );
                let mut cylinder = None;
                let mut flat = None;
                match shape {
                    Some((
                        crate::DesktopShape::Cylinder {
                            pose,
                            radius,
                            central_angle,
                            aspect_ratio,
                        },
                        sub_image,
                    )) => {
                        let mut raw = xr::CompositionLayerCylinderKHR::new()
                            .space(&local_space)
                            .eye_visibility(xr::EyeVisibility::BOTH)
                            .sub_image(sub_image)
                            .pose(xr_pose(pose))
                            .radius(radius)
                            .central_angle(central_angle)
                            .aspect_ratio(aspect_ratio)
                            .into_raw();
                        raw.next = fade_next;
                        // SAFETY: the raw layer came from the builder above with
                        // live handles; `next` points at `color_scale_bias`,
                        // which outlives the xrEndFrame call below.
                        cylinder = Some(unsafe { xr::CompositionLayerCylinderKHR::from_raw(raw) });
                    }
                    Some((crate::DesktopShape::Quad { pose, size }, sub_image)) => {
                        let mut raw = xr::CompositionLayerQuad::new()
                            .space(&local_space)
                            .eye_visibility(xr::EyeVisibility::BOTH)
                            .sub_image(sub_image)
                            .pose(xr_pose(pose))
                            .size(xr::Extent2Df {
                                width: size[0],
                                height: size[1],
                            })
                            .into_raw();
                        raw.next = fade_next;
                        // SAFETY: as for the cylinder above.
                        flat = Some(unsafe { xr::CompositionLayerQuad::from_raw(raw) });
                    }
                    None => {}
                }
                let mut layers: Vec<&xr::CompositionLayerBase<'_, xr::Vulkan>> = Vec::with_capacity(
                    1 + goo_quads.len() + quads.len() + fg_goo_quads.len() + fg_quads.len(),
                );
                if let Some(layer) = &cylinder {
                    layers.push(layer);
                }
                if let Some(layer) = &flat {
                    layers.push(layer);
                }
                for quad in &goo_quads {
                    layers.push(quad);
                }
                for quad in &quads {
                    layers.push(quad);
                }
                for quad in &fg_goo_quads {
                    layers.push(quad);
                }
                for quad in &fg_quads {
                    layers.push(quad);
                }
                if layers.len() > max_layer_count {
                    if !layer_limit_warned {
                        layer_limit_warned = true;
                        log::warn!(
                            "OpenXR desktop frame exceeded max_layer_count ({} > {max_layer_count}); truncating extra layers",
                            layers.len()
                        );
                    }
                    layers.truncate(max_layer_count);
                }
                frame_stream
                    .end(frame.predicted_display_time, blend_mode, &layers)
                    .map_err(|error| BootstrapError::new("end OpenXR desktop frame", error))?;
                sequence.end_frame_without_image()?;
                report.frames_presented = report.frames_presented.saturating_add(1);
                report.desktop_frames_presented = report.desktop_frames_presented.saturating_add(1);
                report.desktop_copies = desktop_layer.copies;
                if let Some(frame_id) = decoded_remote_frame_id.filter(|_| remote_decoded.is_some())
                {
                    report.decoded_remote_frames_presented =
                        report.decoded_remote_frames_presented.saturating_add(1);
                    report.last_decoded_remote_frame_id = Some(frame_id);
                    last_decoded_remote_frame_id = Some(frame_id);
                }
                continue;
            }

            let image_index = swapchain
                .acquire_image()
                .map_err(|error| BootstrapError::new("acquire OpenXR swapchain image", error))?;
            sequence.acquire_image()?;
            swapchain
                .wait_image(xr::Duration::INFINITE)
                .map_err(|error| BootstrapError::new("wait OpenXR swapchain image", error))?;
            sequence.wait_image()?;

            let decoded_presented = decoded.is_some();
            if let Some((decoded, revision)) = decoded {
                let warped = match ssw_warp.as_ref() {
                    Some(warp) => {
                        renderer.submit_warped(image_index as usize, decoded, revision, warp)?
                    }
                    None => false,
                };
                if !warped {
                    renderer.submit_decoded(image_index as usize, decoded, revision)?;
                }
            } else {
                renderer.submit(
                    image_index as usize,
                    synthetic_frame,
                    last_remote_synthetic.is_some(),
                )?;
            }
            sequence.submit_render()?;
            swapchain
                .release_image()
                .map_err(|error| BootstrapError::new("release OpenXR swapchain image", error))?;
            sequence.release_image()?;

            let projection_view = |index: usize| {
                let configured = &views[index];
                let located = &located_views[index];
                let rendered = decoded.and_then(|(image, _)| image.projection);
                let (pose, fov) = if let Some(rendered) = rendered {
                    let eye = rendered
                        .eye_pose(index)
                        .expect("two validated controlled stereo eyes");
                    let fov = if rendered.uses_headset_fov() {
                        located.fov
                    } else {
                        let [left, right, up, down] = rendered.fov();
                        xr::Fovf {
                            angle_left: left,
                            angle_right: right,
                            angle_up: up,
                            angle_down: down,
                        }
                    };
                    (
                        xr::Posef {
                            position: xr::Vector3f {
                                x: eye.position[0],
                                y: eye.position[1],
                                z: eye.position[2],
                            },
                            orientation: xr::Quaternionf {
                                x: eye.orientation[0],
                                y: eye.orientation[1],
                                z: eye.orientation[2],
                                w: eye.orientation[3],
                            },
                        },
                        fov,
                    )
                } else {
                    (located.pose, located.fov)
                };
                xr::CompositionLayerProjectionView::new()
                    .pose(pose)
                    .fov(fov)
                    .sub_image(
                        xr::SwapchainSubImage::new()
                            .swapchain(&swapchain)
                            .image_array_index(index as u32)
                            .image_rect(xr::Rect2Di {
                                offset: xr::Offset2Di { x: 0, y: 0 },
                                extent: xr::Extent2Di {
                                    width: configured.recommended_image_rect_width as i32,
                                    height: configured.recommended_image_rect_height as i32,
                                },
                            }),
                    )
            };
            let projection_views = [projection_view(0), projection_view(1)];
            let mut projection = xr::CompositionLayerProjection::new()
                .space(&local_space)
                .views(&projection_views)
                .into_raw();
            projection.next = fade_next;
            // SAFETY: built above with live handles and views; `next` points at
            // `color_scale_bias`, which outlives the xrEndFrame call below.
            let projection = unsafe { xr::CompositionLayerProjection::from_raw(projection) };
            // Draw the «Gota» layers whose scene changed, then upload changed
            // overlay content (only when its revision moved), and compose
            // every quad whose layer has released an image.
            goo_layers.draw(&mut overlay, &overlay_output.goo)?;
            goo_layers.draw(&mut overlay, &overlay_output.foreground_goo)?;
            let goo_quads = goo_layers.quads(&local_space, &overlay_output.goo);
            let fg_goo_quads = goo_layers.quads(&local_space, &overlay_output.foreground_goo);
            for quad in overlay_output
                .quads
                .iter()
                .chain(&overlay_output.foreground_quads)
            {
                let uploaded = overlay_layers.uploaded_revision(quad.layer);
                if let Some(image) = overlay.latest_image(quad.layer, uploaded) {
                    overlay_layers.upload(quad.layer, &image)?;
                }
            }
            let submittable_quads: Vec<crate::OverlayQuad> = overlay_output
                .quads
                .iter()
                .copied()
                .filter(|quad| {
                    crate::quad_should_submit(quad, overlay_layers.len(), fade_available)
                        && overlay_layers.is_ready(quad.layer)
                })
                .collect();
            let submittable_fg_quads: Vec<crate::OverlayQuad> = overlay_output
                .foreground_quads
                .iter()
                .copied()
                .filter(|quad| {
                    crate::quad_should_submit(quad, overlay_layers.len(), fade_available)
                        && overlay_layers.is_ready(quad.layer)
                })
                .collect();
            let quad_biases: Vec<Option<xr::sys::CompositionLayerColorScaleBiasKHR>> =
                submittable_quads
                    .iter()
                    .map(|quad| quad_color_scale_bias(quad, fade_available))
                    .collect();
            let fg_quad_biases: Vec<Option<xr::sys::CompositionLayerColorScaleBiasKHR>> =
                submittable_fg_quads
                    .iter()
                    .map(|quad| quad_color_scale_bias(quad, fade_available))
                    .collect();
            let quads = prepare_overlay_quads(
                &submittable_quads,
                &overlay_layers,
                &overlay_specs,
                &local_space,
                &quad_biases,
            );
            let fg_quads = prepare_overlay_quads(
                &submittable_fg_quads,
                &overlay_layers,
                &overlay_specs,
                &local_space,
                &fg_quad_biases,
            );
            // The native desktop layer is opaque: brightness scales its colour.
            let surface_bias = brightness
                .dimmed()
                .filter(|_| fade_available)
                .map(|scale| scale_bias([scale, scale, scale, 1.0]));
            let surface_next = surface_bias.as_ref().map_or(ptr::null(), |bias| {
                (bias as *const xr::sys::CompositionLayerColorScaleBiasKHR).cast()
            });
            let surface_quad = overlay_output
                .surface_layer
                .filter(|request| request.visible)
                .zip(surface_layer.as_ref())
                .filter(|(request, _)| {
                    crate::quad_is_submittable(
                        &crate::OverlayQuad::new(0, request.pose, request.size),
                        1,
                    )
                })
                .map(|(request, layer)| {
                    let mut raw = xr::CompositionLayerQuad::new()
                        .space(&local_space)
                        .eye_visibility(xr::EyeVisibility::BOTH)
                        .sub_image(
                            xr::SwapchainSubImage::new()
                                .swapchain(layer.swapchain())
                                .image_array_index(0)
                                .image_rect(xr::Rect2Di {
                                    offset: xr::Offset2Di { x: 0, y: 0 },
                                    extent: xr::Extent2Di {
                                        width: layer.width as i32,
                                        height: layer.height as i32,
                                    },
                                }),
                        )
                        .pose(xr_pose(request.pose))
                        .size(xr::Extent2Df {
                            width: request.size[0],
                            height: request.size[1],
                        })
                        .into_raw();
                    raw.next = surface_next;
                    // SAFETY: built above with live handles; `next` points at
                    // `surface_bias`, which outlives the xrEndFrame call below.
                    unsafe { xr::CompositionLayerQuad::from_raw(raw) }
                });
            let mut layers: Vec<&xr::CompositionLayerBase<'_, xr::Vulkan>> = Vec::with_capacity(
                2 + goo_quads.len() + quads.len() + fg_goo_quads.len() + fg_quads.len(),
            );
            layers.push(&projection);
            if let Some(quad) = &surface_quad {
                layers.push(quad);
            }
            for quad in &goo_quads {
                layers.push(quad);
            }
            for quad in &quads {
                layers.push(quad);
            }
            for quad in &fg_goo_quads {
                layers.push(quad);
            }
            for quad in &fg_quads {
                layers.push(quad);
            }
            if layers.len() > max_layer_count {
                if !layer_limit_warned {
                    layer_limit_warned = true;
                    log::warn!(
                        "OpenXR frame exceeded max_layer_count ({} > {max_layer_count}); truncating extra layers",
                        layers.len()
                    );
                }
                layers.truncate(max_layer_count);
            }
            frame_stream
                .end(frame.predicted_display_time, blend_mode, &layers)
                .map_err(|error| BootstrapError::new("end OpenXR frame", error))?;
            sequence.end_frame()?;
            let remote_presented = last_remote_synthetic.is_some();
            let decoded_remote_presented = remote_decoded.is_some();
            if decoded_remote_presented && report.decoded_remote_frames_presented == 0 {
                log::info!(
                "M8 first remote decoded stereo frame presented successfully (frame_id={} swapchain_image={image_index})",
                decoded_remote_frame_id.expect("remote decoded frame selected")
            );
            } else if decoded_presented
                && decoded_remote_frame_id.is_none()
                && report.decoded_local_frames_presented == 0
            {
                log::info!(
                "M8 first local hardware-decoded stereo frame presented successfully (swapchain_image={image_index})"
            );
            } else if remote_presented && report.synthetic_remote_frames_presented == 0 {
                log::info!(
                "M7 first remote synthetic stereo frame presented successfully (frame_id={} swapchain_image={image_index})",
                synthetic_frame.frame_id.get()
            );
            } else if report.frames_presented == 0 {
                log::info!(
                "M7 first local synthetic stereo frame presented successfully (frame_id={} swapchain_image={image_index})",
                synthetic_frame.frame_id.get()
            );
            }
            report.frames_presented = report.frames_presented.saturating_add(1);
            if decoded.is_some_and(|(image, _)| image.projection.is_some()) {
                if report.decoded_stereo_projection_frames == 0 {
                    log::info!("CAL5 first SBS projection submitted: distinct eye crops, retained rendered-head pose, nominal FOV/IPD; not physical approval");
                }
                report.decoded_stereo_projection_frames =
                    report.decoded_stereo_projection_frames.saturating_add(1);
            }
            if decoded_remote_presented {
                let frame_id = decoded_remote_frame_id.expect("presented remote identity");
                report.decoded_remote_frames_presented =
                    report.decoded_remote_frames_presented.saturating_add(1);
                if remote_reused {
                    report.decoded_remote_frames_reused =
                        report.decoded_remote_frames_reused.saturating_add(1);
                }
                report.first_decoded_remote_frame_id.get_or_insert(frame_id);
                report.last_decoded_remote_frame_id = Some(frame_id);
                last_decoded_remote_frame_id = Some(frame_id);
            } else if decoded_remote_frame_id.is_some() {
                report.decoded_remote_fallback_frames =
                    report.decoded_remote_fallback_frames.saturating_add(1);
            } else if decoded_presented {
                report.decoded_local_frames_presented =
                    report.decoded_local_frames_presented.saturating_add(1);
            } else if remote_presented {
                report.synthetic_remote_frames_presented =
                    report.synthetic_remote_frames_presented.saturating_add(1);
                if remote_reused {
                    report.synthetic_remote_frames_reused =
                        report.synthetic_remote_frames_reused.saturating_add(1);
                }
                report
                    .first_synthetic_remote_frame_id
                    .get_or_insert(synthetic_frame.frame_id.get());
                report.last_synthetic_remote_frame_id = Some(synthetic_frame.frame_id.get());
            } else {
                report.synthetic_local_frames_presented =
                    report.synthetic_local_frames_presented.saturating_add(1);
                report
                    .first_synthetic_local_frame_id
                    .get_or_insert(synthetic_frame.frame_id.get());
                report.last_synthetic_local_frame_id = Some(synthetic_frame.frame_id.get());
            }
        }

        Ok(())
    })();
    if surface_layer.is_some() {
        overlay.surface_layer_destroyed();
        drop(surface_layer.take());
        log::info!("SnailXR surface layer destroyed on shutdown");
    }
    live_vulkan(
        AndroidVulkanLivePhase::Shutdown,
        &mut AndroidVulkanProbeContext {
            vulkan: &mut vulkan,
            live_replacement_safe: false,
            live_mode: true,
        },
    );
    log::info!(
        "UX-8 overlay summary: layers={} uploads={} upload_bytes={} deferred_uploads={}",
        overlay_layers.len(),
        overlay_layers.uploads,
        overlay_layers.upload_bytes,
        overlay_layers.deferred_uploads
    );
    goo_layers.log_summary();
    loop_result?;

    log::info!("OpenXR Quest client report: {report:?}");
    Ok(report)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct NativeTimeProbe {
    monotonic_ns: u64,
    xr_time: xr::Time,
    round_trip_error_ns: u64,
}

fn probe_native_time_conversion(
    instance: &xr::Instance,
) -> Result<NativeTimeProbe, BootstrapError> {
    let conversion = instance
        .exts()
        .khr_convert_timespec_time
        .as_ref()
        .ok_or_else(|| {
            BootstrapError::new(
                "probe OpenXR native time conversion",
                "enabled extension table is unavailable",
            )
        })?;

    let mut source = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `source` points to initialized writable storage and
    // `CLOCK_MONOTONIC` is supported by Android.
    if unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut source) } != 0 {
        return Err(BootstrapError::new(
            "probe OpenXR native time conversion",
            std::io::Error::last_os_error(),
        ));
    }

    let monotonic_ns = checked_timespec_ns(source)?;
    let mut xr_time = xr::Time::from_nanos(0);
    // SAFETY: The extension was enabled when `instance` was created. All
    // pointers refer to initialized storage valid for the duration of the call.
    let forward_result = unsafe {
        (conversion.convert_timespec_time_to_time)(instance.as_raw(), &source, &mut xr_time)
    };
    if forward_result != xr::sys::Result::SUCCESS {
        return Err(BootstrapError::new(
            "convert CLOCK_MONOTONIC to OpenXR time",
            format!("xrConvertTimespecTimeToTimeKHR returned {forward_result:?}"),
        ));
    }

    let round_trip_ns = xr_time_to_monotonic_ns(instance, xr_time)?;
    Ok(NativeTimeProbe {
        monotonic_ns,
        xr_time,
        round_trip_error_ns: monotonic_ns.abs_diff(round_trip_ns),
    })
}

/// Reads Android `CLOCK_MONOTONIC` in the same headset domain used by tracking.
pub fn headset_monotonic_now() -> Result<TimestampNs, BootstrapError> {
    let mut value = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `value` points to initialized writable storage and
    // `CLOCK_MONOTONIC` is supported by Android.
    if unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut value) } != 0 {
        return Err(BootstrapError::new(
            "read CLOCK_MONOTONIC for tracking",
            std::io::Error::last_os_error(),
        ));
    }
    Ok(TimestampNs::new(
        ClockDomain::Headset,
        checked_timespec_ns(value)?,
    ))
}

fn xr_time_to_headset_timestamp(
    instance: &xr::Instance,
    time: xr::Time,
) -> Result<TimestampNs, BootstrapError> {
    Ok(TimestampNs::new(
        ClockDomain::Headset,
        xr_time_to_monotonic_ns(instance, time)?,
    ))
}

fn xr_time_to_monotonic_ns(instance: &xr::Instance, time: xr::Time) -> Result<u64, BootstrapError> {
    let conversion = instance
        .exts()
        .khr_convert_timespec_time
        .as_ref()
        .ok_or_else(|| {
            BootstrapError::new(
                "convert OpenXR time to CLOCK_MONOTONIC",
                "enabled extension table is unavailable",
            )
        })?;
    let mut value = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: The extension was enabled with this instance and `value` remains
    // writable for the complete call.
    let result =
        unsafe { (conversion.convert_time_to_timespec_time)(instance.as_raw(), time, &mut value) };
    if result != xr::sys::Result::SUCCESS {
        return Err(BootstrapError::new(
            "convert OpenXR time to CLOCK_MONOTONIC",
            format!("xrConvertTimeToTimespecTimeKHR returned {result:?}"),
        ));
    }
    checked_timespec_ns(value)
}

fn checked_timespec_ns(value: libc::timespec) -> Result<u64, BootstrapError> {
    timespec_parts_to_nanos(i128::from(value.tv_sec), i128::from(value.tv_nsec)).ok_or_else(|| {
        BootstrapError::new(
            "convert POSIX timespec to nanoseconds",
            format!(
                "invalid or overflowing timespec: tv_sec={} tv_nsec={}",
                value.tv_sec, value.tv_nsec
            ),
        )
    })
}

struct TrackingObserver {
    generation: ReferenceSpaceGeneration,
    session_seen: bool,
    pending_reference_change: Option<xr::Time>,
    head_state: Option<ObservationState>,
    left_state: Option<ObservationState>,
    right_state: Option<ObservationState>,
    head_pose: Option<PoseSample>,
    left_pose: Option<PoseSample>,
    right_pose: Option<PoseSample>,
}

impl TrackingObserver {
    fn new() -> Self {
        Self {
            generation: ReferenceSpaceGeneration::INITIAL,
            session_seen: false,
            pending_reference_change: None,
            head_state: None,
            left_state: None,
            right_state: None,
            head_pose: None,
            left_pose: None,
            right_pose: None,
        }
    }

    fn on_session_begin(&mut self, report: &mut BootstrapReport) -> Result<(), BootstrapError> {
        if self.session_seen {
            self.pending_reference_change = None;
            self.advance_generation("resumed OpenXR session", report)?;
        } else {
            self.session_seen = true;
            report.reference_space_generation = self.generation.get();
            log::info!(
                "M6 local tracking reference-space generation={}",
                self.generation.get()
            );
        }
        Ok(())
    }

    fn on_reference_space_change(&mut self, change_time: xr::Time, report: &mut BootstrapReport) {
        report.reference_space_change_events =
            report.reference_space_change_events.saturating_add(1);
        self.pending_reference_change = Some(change_time);
        log::info!(
            "M6 LOCAL reference-space change pending at XrTime={}",
            change_time.as_nanos()
        );
    }

    fn generation_at(
        &mut self,
        evaluation_time: xr::Time,
        report: &mut BootstrapReport,
    ) -> Result<ReferenceSpaceGeneration, BootstrapError> {
        if self.pending_reference_change.is_some_and(|change_time| {
            reference_change_is_effective(change_time.as_nanos(), evaluation_time.as_nanos())
        }) {
            self.pending_reference_change = None;
            self.advance_generation("effective LOCAL reference-space change", report)?;
        }
        Ok(self.generation)
    }

    fn advance_generation(
        &mut self,
        reason: &str,
        report: &mut BootstrapReport,
    ) -> Result<(), BootstrapError> {
        self.generation = self.generation.checked_next().ok_or_else(|| {
            BootstrapError::new(
                "advance M6 reference-space generation",
                "u32 generation exhausted",
            )
        })?;
        report.reference_space_generation = self.generation.get();
        report.reference_space_resets = report.reference_space_resets.saturating_add(1);
        self.reset_continuity();
        log::info!(
            "M6 local tracking reference-space generation={} reason={reason}",
            self.generation.get()
        );
        Ok(())
    }

    fn reset_continuity(&mut self) {
        self.head_state = None;
        self.left_state = None;
        self.right_state = None;
        self.head_pose = None;
        self.left_pose = None;
        self.right_pose = None;
    }

    fn observe(&mut self, snapshot: TrackingSnapshot, report: &mut BootstrapReport) {
        report.tracking_snapshots_observed = report.tracking_snapshots_observed.saturating_add(1);
        record_timestamp(
            snapshot.observed_time.as_nanos(),
            &mut report.first_observed_time_ns,
            &mut report.last_observed_time_ns,
            &mut report.tracking_timestamp_regressions,
        );
        record_timestamp(
            snapshot.pose_time.as_nanos(),
            &mut report.first_pose_time_ns,
            &mut report.last_pose_time_ns,
            &mut report.tracking_timestamp_regressions,
        );
        record_timestamp(
            snapshot.target_display_time.as_nanos(),
            &mut report.first_target_display_time_ns,
            &mut report.last_target_display_time_ns,
            &mut report.tracking_timestamp_regressions,
        );

        let (head_state, head_changed) = update_observation(
            "head",
            Some(snapshot.head),
            &mut self.head_state,
            &mut self.head_pose,
        );
        if matches!(
            head_state,
            ObservationState::Tracked | ObservationState::Inferred
        ) && report.head_tracked_samples == 0
            && report.head_inferred_samples == 0
        {
            log_pose_sample("head", "first valid", snapshot.head);
        }
        if head_state == ObservationState::Invalid && report.head_invalid_samples == 0 {
            log_pose_sample("head", "first invalid", snapshot.head);
        }
        if head_changed && report.head_pose_changes == 0 {
            log_pose_sample("head", "first changed", snapshot.head);
        }
        match head_state {
            ObservationState::Tracked => {
                report.head_tracked_samples = report.head_tracked_samples.saturating_add(1);
            }
            ObservationState::Inferred => {
                report.head_inferred_samples = report.head_inferred_samples.saturating_add(1);
            }
            ObservationState::Invalid | ObservationState::Inactive => {
                report.head_invalid_samples = report.head_invalid_samples.saturating_add(1);
            }
        }
        if head_changed {
            report.head_pose_changes = report.head_pose_changes.saturating_add(1);
        }

        let left = snapshot.controllers[0].map(|controller| controller.pose);
        if left.is_some() {
            report.left_pose_locations = report.left_pose_locations.saturating_add(1);
        }
        let (left_state, left_changed) = update_observation(
            "left controller",
            left,
            &mut self.left_state,
            &mut self.left_pose,
        );
        if matches!(
            left_state,
            ObservationState::Tracked | ObservationState::Inferred
        ) && report.left_tracked_samples == 0
            && report.left_inferred_samples == 0
        {
            log_pose_sample(
                "left controller",
                "first valid",
                left.expect("valid observation has a sample"),
            );
        }
        if left_state == ObservationState::Invalid && report.left_invalid_samples == 0 {
            log_pose_sample(
                "left controller",
                "first invalid",
                left.expect("invalid active observation has a sample"),
            );
        }
        if left_changed && report.left_pose_changes == 0 {
            log_pose_sample(
                "left controller",
                "first changed",
                left.expect("changed observation has a sample"),
            );
        }
        match left_state {
            ObservationState::Tracked => {
                report.left_tracked_samples = report.left_tracked_samples.saturating_add(1);
            }
            ObservationState::Inferred => {
                report.left_inferred_samples = report.left_inferred_samples.saturating_add(1);
            }
            ObservationState::Invalid => {
                report.left_invalid_samples = report.left_invalid_samples.saturating_add(1);
            }
            ObservationState::Inactive => {
                report.left_inactive_samples = report.left_inactive_samples.saturating_add(1);
            }
        }
        if left_changed {
            report.left_pose_changes = report.left_pose_changes.saturating_add(1);
        }

        let right = snapshot.controllers[1].map(|controller| controller.pose);
        if right.is_some() {
            report.right_pose_locations = report.right_pose_locations.saturating_add(1);
        }
        let (right_state, right_changed) = update_observation(
            "right controller",
            right,
            &mut self.right_state,
            &mut self.right_pose,
        );
        if matches!(
            right_state,
            ObservationState::Tracked | ObservationState::Inferred
        ) && report.right_tracked_samples == 0
            && report.right_inferred_samples == 0
        {
            log_pose_sample(
                "right controller",
                "first valid",
                right.expect("valid observation has a sample"),
            );
        }
        if right_state == ObservationState::Invalid && report.right_invalid_samples == 0 {
            log_pose_sample(
                "right controller",
                "first invalid",
                right.expect("invalid active observation has a sample"),
            );
        }
        if right_changed && report.right_pose_changes == 0 {
            log_pose_sample(
                "right controller",
                "first changed",
                right.expect("changed observation has a sample"),
            );
        }
        match right_state {
            ObservationState::Tracked => {
                report.right_tracked_samples = report.right_tracked_samples.saturating_add(1);
            }
            ObservationState::Inferred => {
                report.right_inferred_samples = report.right_inferred_samples.saturating_add(1);
            }
            ObservationState::Invalid => {
                report.right_invalid_samples = report.right_invalid_samples.saturating_add(1);
            }
            ObservationState::Inactive => {
                report.right_inactive_samples = report.right_inactive_samples.saturating_add(1);
            }
        }
        if right_changed {
            report.right_pose_changes = report.right_pose_changes.saturating_add(1);
        }
    }
}

fn record_timestamp(
    current: u64,
    first: &mut Option<u64>,
    last: &mut Option<u64>,
    regressions: &mut u64,
) {
    first.get_or_insert(current);
    if last.is_some_and(|previous| current < previous) {
        *regressions = regressions.saturating_add(1);
    }
    *last = Some(current);
}

fn update_observation(
    label: &str,
    sample: Option<PoseSample>,
    previous_state: &mut Option<ObservationState>,
    previous_pose: &mut Option<PoseSample>,
) -> (ObservationState, bool) {
    let current_state = observation_state(sample.as_ref());
    if *previous_state != Some(current_state) {
        log::info!("M6 {label} tracking state={current_state:?}");
    }
    let changed = sample
        .zip(*previous_pose)
        .is_some_and(|(current, previous)| pose_changed(previous, current));
    *previous_pose = match current_state {
        ObservationState::Tracked | ObservationState::Inferred => sample,
        ObservationState::Inactive | ObservationState::Invalid => None,
    };
    *previous_state = Some(current_state);
    (current_state, changed)
}

fn log_pose_sample(label: &str, phase: &str, sample: PoseSample) {
    log::info!(
        "M6 {label} {phase} pose position={:?} orientation={:?} linear_velocity={:?} angular_velocity={:?} validity={:?} predicted={}",
        sample.pose.position,
        sample.pose.orientation,
        sample.pose.linear_velocity,
        sample.pose.angular_velocity,
        sample.validity,
        sample.predicted
    );
}

struct ActionProbe {
    action_set: xr::ActionSet,
    grip_pose: xr::Action<xr::Posef>,
    aim_pose: xr::Action<xr::Posef>,
    a_click: xr::Action<bool>,
    a_touch: xr::Action<bool>,
    b_click: xr::Action<bool>,
    b_touch: xr::Action<bool>,
    x_click: xr::Action<bool>,
    x_touch: xr::Action<bool>,
    y_click: xr::Action<bool>,
    y_touch: xr::Action<bool>,
    menu_click: xr::Action<bool>,
    trigger_value: xr::Action<f32>,
    trigger_touch: xr::Action<bool>,
    squeeze_value: xr::Action<f32>,
    thumbstick: xr::Action<xr::Vector2f>,
    thumbstick_click: xr::Action<bool>,
    thumbstick_touch: xr::Action<bool>,
    thumbrest_touch: xr::Action<bool>,
    haptic_out: xr::Action<xr::Haptic>,
    left_hand: xr::Path,
    right_hand: xr::Path,
    touch_profile: xr::Path,
    touch_plus_profile: Option<xr::Path>,
    left_space: xr::Space,
    right_space: xr::Space,
    left_aim_space: xr::Space,
    right_aim_space: xr::Space,
    left_profile: xr::Path,
    right_profile: xr::Path,
    left_active: bool,
    right_active: bool,
    profile_refresh_pending: bool,
    controller_hold: ControllerPoseHold,
}

impl ActionProbe {
    fn create(
        instance: &xr::Instance,
        session: &xr::Session<xr::Vulkan>,
        report: &mut BootstrapReport,
    ) -> Result<Self, BootstrapError> {
        let left_hand = xr_path(instance, "/user/hand/left")?;
        let right_hand = xr_path(instance, "/user/hand/right")?;
        let hands = [left_hand, right_hand];
        let left_grip = xr_path(instance, "/user/hand/left/input/grip/pose")?;
        let right_grip = xr_path(instance, "/user/hand/right/input/grip/pose")?;
        let left_aim = xr_path(instance, "/user/hand/left/input/aim/pose")?;
        let right_aim = xr_path(instance, "/user/hand/right/input/aim/pose")?;
        let right_a_click = xr_path(instance, "/user/hand/right/input/a/click")?;
        let right_a_touch = xr_path(instance, "/user/hand/right/input/a/touch")?;
        let right_b_click = xr_path(instance, "/user/hand/right/input/b/click")?;
        let right_b_touch = xr_path(instance, "/user/hand/right/input/b/touch")?;
        let left_x_click = xr_path(instance, "/user/hand/left/input/x/click")?;
        let left_x_touch = xr_path(instance, "/user/hand/left/input/x/touch")?;
        let left_y_click = xr_path(instance, "/user/hand/left/input/y/click")?;
        let left_y_touch = xr_path(instance, "/user/hand/left/input/y/touch")?;
        let left_menu_click = xr_path(instance, "/user/hand/left/input/menu/click")?;
        let left_trigger_val = xr_path(instance, "/user/hand/left/input/trigger/value")?;
        let right_trigger_val = xr_path(instance, "/user/hand/right/input/trigger/value")?;
        let left_trigger_touch = xr_path(instance, "/user/hand/left/input/trigger/touch")?;
        let right_trigger_touch = xr_path(instance, "/user/hand/right/input/trigger/touch")?;
        let left_squeeze_val = xr_path(instance, "/user/hand/left/input/squeeze/value")?;
        let right_squeeze_val = xr_path(instance, "/user/hand/right/input/squeeze/value")?;
        let left_thumbstick = xr_path(instance, "/user/hand/left/input/thumbstick")?;
        let right_thumbstick = xr_path(instance, "/user/hand/right/input/thumbstick")?;
        let left_stick_click = xr_path(instance, "/user/hand/left/input/thumbstick/click")?;
        let right_stick_click = xr_path(instance, "/user/hand/right/input/thumbstick/click")?;
        let left_stick_touch = xr_path(instance, "/user/hand/left/input/thumbstick/touch")?;
        let right_stick_touch = xr_path(instance, "/user/hand/right/input/thumbstick/touch")?;
        let left_thumbrest_touch = xr_path(instance, "/user/hand/left/input/thumbrest/touch")?;
        let right_thumbrest_touch = xr_path(instance, "/user/hand/right/input/thumbrest/touch")?;
        let left_haptic = xr_path(instance, "/user/hand/left/output/haptic")?;
        let right_haptic = xr_path(instance, "/user/hand/right/output/haptic")?;

        let touch_profile = xr_path(instance, "/interaction_profiles/oculus/touch_controller")?;
        let touch_plus_profile = report
            .touch_plus_extension_available
            .then(|| xr_path(instance, "/interaction_profiles/meta/touch_controller_plus"))
            .transpose()?;
        let simple_profile = xr_path(instance, "/interaction_profiles/khr/simple_controller")?;

        let action_set = instance
            .create_action_set("snail_tracking", "SnailXR tracking", 0)
            .map_err(|error| BootstrapError::new("create M6 OpenXR action set", error))?;
        let grip_pose = action_set
            .create_action::<xr::Posef>("hand_grip_pose", "Hand grip pose", &hands)
            .map_err(|error| BootstrapError::new("create M6 grip pose action", error))?;
        // Pointing ray of the in-headset menu laser (UX-8); never sent to the PC.
        let aim_pose = action_set
            .create_action::<xr::Posef>("hand_aim_pose", "Hand aim pose", &hands)
            .map_err(|error| BootstrapError::new("create aim pose action", error))?;
        let a_click = action_set
            .create_action::<bool>("a_click", "Button A click", &[right_hand])
            .map_err(|error| BootstrapError::new("create OpenXR a_click action", error))?;
        let a_touch = action_set
            .create_action::<bool>("a_touch", "Button A touch", &[right_hand])
            .map_err(|error| BootstrapError::new("create OpenXR a_touch action", error))?;
        let b_click = action_set
            .create_action::<bool>("b_click", "Button B click", &[right_hand])
            .map_err(|error| BootstrapError::new("create OpenXR b_click action", error))?;
        let b_touch = action_set
            .create_action::<bool>("b_touch", "Button B touch", &[right_hand])
            .map_err(|error| BootstrapError::new("create OpenXR b_touch action", error))?;
        let x_click = action_set
            .create_action::<bool>("x_click", "Button X click", &[left_hand])
            .map_err(|error| BootstrapError::new("create OpenXR x_click action", error))?;
        let x_touch = action_set
            .create_action::<bool>("x_touch", "Button X touch", &[left_hand])
            .map_err(|error| BootstrapError::new("create OpenXR x_touch action", error))?;
        let y_click = action_set
            .create_action::<bool>("y_click", "Button Y click", &[left_hand])
            .map_err(|error| BootstrapError::new("create OpenXR y_click action", error))?;
        let y_touch = action_set
            .create_action::<bool>("y_touch", "Button Y touch", &[left_hand])
            .map_err(|error| BootstrapError::new("create OpenXR y_touch action", error))?;
        let menu_click = action_set
            .create_action::<bool>("menu_click", "Menu click", &[left_hand])
            .map_err(|error| BootstrapError::new("create OpenXR menu_click action", error))?;
        let trigger_value = action_set
            .create_action::<f32>("trigger_value", "Trigger pull", &hands)
            .map_err(|error| BootstrapError::new("create OpenXR trigger_value action", error))?;
        let trigger_touch = action_set
            .create_action::<bool>("trigger_touch", "Trigger touch", &hands)
            .map_err(|error| BootstrapError::new("create OpenXR trigger_touch action", error))?;
        let squeeze_value = action_set
            .create_action::<f32>("squeeze_value", "Squeeze pull", &hands)
            .map_err(|error| BootstrapError::new("create OpenXR squeeze_value action", error))?;
        let thumbstick = action_set
            .create_action::<xr::Vector2f>("thumbstick", "Thumbstick", &hands)
            .map_err(|error| BootstrapError::new("create OpenXR thumbstick action", error))?;
        let thumbstick_click = action_set
            .create_action::<bool>("thumbstick_click", "Thumbstick click", &hands)
            .map_err(|error| BootstrapError::new("create OpenXR thumbstick_click action", error))?;
        let thumbstick_touch = action_set
            .create_action::<bool>("thumbstick_touch", "Thumbstick touch", &hands)
            .map_err(|error| BootstrapError::new("create OpenXR thumbstick_touch action", error))?;
        let thumbrest_touch = action_set
            .create_action::<bool>("thumbrest_touch", "Thumbrest touch", &hands)
            .map_err(|error| BootstrapError::new("create OpenXR thumbrest_touch action", error))?;
        let haptic_out = action_set
            .create_action::<xr::Haptic>("haptic", "Haptic vibration", &hands)
            .map_err(|error| BootstrapError::new("create OpenXR haptic action", error))?;

        let touch_bindings = [
            xr::Binding::new(&grip_pose, left_grip),
            xr::Binding::new(&grip_pose, right_grip),
            xr::Binding::new(&aim_pose, left_aim),
            xr::Binding::new(&aim_pose, right_aim),
            xr::Binding::new(&a_click, right_a_click),
            xr::Binding::new(&a_touch, right_a_touch),
            xr::Binding::new(&b_click, right_b_click),
            xr::Binding::new(&b_touch, right_b_touch),
            xr::Binding::new(&x_click, left_x_click),
            xr::Binding::new(&x_touch, left_x_touch),
            xr::Binding::new(&y_click, left_y_click),
            xr::Binding::new(&y_touch, left_y_touch),
            xr::Binding::new(&menu_click, left_menu_click),
            xr::Binding::new(&trigger_value, left_trigger_val),
            xr::Binding::new(&trigger_value, right_trigger_val),
            xr::Binding::new(&trigger_touch, left_trigger_touch),
            xr::Binding::new(&trigger_touch, right_trigger_touch),
            xr::Binding::new(&squeeze_value, left_squeeze_val),
            xr::Binding::new(&squeeze_value, right_squeeze_val),
            xr::Binding::new(&thumbstick, left_thumbstick),
            xr::Binding::new(&thumbstick, right_thumbstick),
            xr::Binding::new(&thumbstick_click, left_stick_click),
            xr::Binding::new(&thumbstick_click, right_stick_click),
            xr::Binding::new(&thumbstick_touch, left_stick_touch),
            xr::Binding::new(&thumbstick_touch, right_stick_touch),
            xr::Binding::new(&thumbrest_touch, left_thumbrest_touch),
            xr::Binding::new(&thumbrest_touch, right_thumbrest_touch),
            xr::Binding::new(&haptic_out, left_haptic),
            xr::Binding::new(&haptic_out, right_haptic),
        ];
        let simple_bindings = [
            xr::Binding::new(&grip_pose, left_grip),
            xr::Binding::new(&grip_pose, right_grip),
            xr::Binding::new(&aim_pose, left_aim),
            xr::Binding::new(&aim_pose, right_aim),
            xr::Binding::new(&haptic_out, left_haptic),
            xr::Binding::new(&haptic_out, right_haptic),
        ];

        report.touch_bindings_suggested = suggest_bindings(
            instance,
            touch_profile,
            &touch_bindings,
            "Oculus Touch full controller + haptics",
        );
        if let Some(profile) = touch_plus_profile {
            report.touch_plus_bindings_suggested = suggest_bindings(
                instance,
                profile,
                &touch_bindings,
                "Meta Touch Plus full controller + haptics",
            );
        } else {
            log::warn!("M6 XR_META_touch_controller_plus is unavailable");
        }
        report.simple_bindings_suggested = suggest_bindings(
            instance,
            simple_profile,
            &simple_bindings,
            "KHR simple-controller grip pose + haptics",
        );

        let left_space = grip_pose
            .create_space(session, left_hand, xr::Posef::IDENTITY)
            .map_err(|error| BootstrapError::new("create left grip action space", error))?;
        let right_space = grip_pose
            .create_space(session, right_hand, xr::Posef::IDENTITY)
            .map_err(|error| BootstrapError::new("create right grip action space", error))?;
        let left_aim_space = aim_pose
            .create_space(session, left_hand, xr::Posef::IDENTITY)
            .map_err(|error| BootstrapError::new("create left aim action space", error))?;
        let right_aim_space = aim_pose
            .create_space(session, right_hand, xr::Posef::IDENTITY)
            .map_err(|error| BootstrapError::new("create right aim action space", error))?;
        session
            .attach_action_sets(&[&action_set])
            .map_err(|error| BootstrapError::new("attach M6 OpenXR action set", error))?;
        report.action_set_attached = true;

        log::info!(
            "M6 action probe attached: grip/aim pose + Touch/Touch Plus buttons/touches/axes/haptics"
        );
        Ok(Self {
            action_set,
            grip_pose,
            aim_pose,
            a_click,
            a_touch,
            b_click,
            b_touch,
            x_click,
            x_touch,
            y_click,
            y_touch,
            menu_click,
            trigger_value,
            trigger_touch,
            squeeze_value,
            thumbstick,
            thumbstick_click,
            thumbstick_touch,
            thumbrest_touch,
            haptic_out,
            left_hand,
            right_hand,
            touch_profile,
            touch_plus_profile,
            left_space,
            right_space,
            left_aim_space,
            right_aim_space,
            left_profile: xr::Path::NULL,
            right_profile: xr::Path::NULL,
            left_active: false,
            right_active: false,
            profile_refresh_pending: true,
            controller_hold: ControllerPoseHold::default(),
        })
    }

    fn request_profile_refresh(&mut self) {
        self.profile_refresh_pending = true;
    }

    fn on_session_end(&mut self) {
        log_action_activity_transition("left", self.left_active, false);
        log_action_activity_transition("right", self.right_active, false);
        self.left_active = false;
        self.right_active = false;
        self.profile_refresh_pending = true;
        self.controller_hold.clear();
    }

    /// Synchronizes OpenXR actions. Returns `Ok(false)` if the runtime reported
    /// `XR_SESSION_NOT_FOCUSED` (focus dropped before the `VISIBLE` event was
    /// polled), leaving `left_active`/`right_active` and `controller_hold`
    /// untouched so the transition frame replays the held controller poses.
    fn synchronize(
        &mut self,
        instance: &xr::Instance,
        session: &xr::Session<xr::Vulkan>,
        report: &mut BootstrapReport,
    ) -> Result<bool, BootstrapError> {
        let active_set = xr::sys::ActiveActionSet {
            action_set: self.action_set.as_raw(),
            subaction_path: xr::Path::NULL,
        };
        let sync_info = xr::sys::ActionsSyncInfo {
            ty: xr::sys::ActionsSyncInfo::TYPE,
            next: ptr::null(),
            count_active_action_sets: 1,
            active_action_sets: &active_set,
        };
        // SAFETY: `session` and `self.action_set` belong to `instance`, and
        // `active_set` lives through the call. Calling the raw entry point lets
        // us distinguish `XR_SESSION_NOT_FOCUSED` (a positive status code that
        // `openxr::Session::sync_actions` discards as `Ok(())`).
        let sync_result = unsafe { (instance.fp().sync_actions)(session.as_raw(), &sync_info) };
        if sync_result == xr::sys::Result::SESSION_NOT_FOCUSED {
            return Ok(false);
        }
        if sync_result.into_raw() < 0 {
            return Err(BootstrapError::new(
                "synchronize M6 OpenXR actions",
                sync_result,
            ));
        }
        report.action_syncs = report.action_syncs.saturating_add(1);

        let left_active = self
            .grip_pose
            .is_active(session, self.left_hand)
            .map_err(|error| BootstrapError::new("query left grip pose activity", error))?;
        let right_active = self
            .grip_pose
            .is_active(session, self.right_hand)
            .map_err(|error| BootstrapError::new("query right grip pose activity", error))?;
        if (left_active && !self.left_active) || (right_active && !self.right_active) {
            self.profile_refresh_pending = true;
        }
        log_action_activity_transition("left", self.left_active, left_active);
        log_action_activity_transition("right", self.right_active, right_active);
        self.left_active = left_active;
        self.right_active = right_active;

        if self.profile_refresh_pending {
            self.refresh_profiles(instance, session, report)?;
            self.profile_refresh_pending = false;
        }

        report.left_pose_ever_active |= left_active;
        report.right_pose_ever_active |= right_active;
        if left_active {
            report.left_action_active_syncs = report.left_action_active_syncs.saturating_add(1);
        }
        if right_active {
            report.right_action_active_syncs = report.right_action_active_syncs.saturating_add(1);
        }
        report.left_touch_grip_ever_active |=
            left_active && self.left_profile == self.touch_profile;
        report.right_touch_grip_ever_active |=
            right_active && self.right_profile == self.touch_profile;
        report.left_touch_plus_grip_ever_active |= left_active
            && self
                .touch_plus_profile
                .is_some_and(|profile| self.left_profile == profile);
        report.right_touch_plus_grip_ever_active |= right_active
            && self
                .touch_plus_profile
                .is_some_and(|profile| self.right_profile == profile);
        Ok(true)
    }

    /// Head and controller tracking at `evaluation_time`. Without focus the
    /// grip actions are inactive (their `*_active` flags are from the last
    /// focused sync), so the controllers repeat their last focused pose.
    fn locate_tracking(
        &mut self,
        instance: &xr::Instance,
        local_space: &xr::Space,
        view_space: &xr::Space,
        evaluation_time: xr::Time,
        generation: ReferenceSpaceGeneration,
        focused: bool,
    ) -> Result<TrackingSnapshot, BootstrapError> {
        let head = locate_pose_sample(view_space, local_space, evaluation_time)?;
        let left = (focused && self.left_active)
            .then(|| {
                locate_pose_sample(&self.left_space, local_space, evaluation_time).map(|pose| {
                    ControllerPoseSample {
                        controller_id: ControllerId::LEFT,
                        pose,
                    }
                })
            })
            .transpose()?;
        let right = (focused && self.right_active)
            .then(|| {
                locate_pose_sample(&self.right_space, local_space, evaluation_time).map(|pose| {
                    ControllerPoseSample {
                        controller_id: ControllerId::RIGHT,
                        pose,
                    }
                })
            })
            .transpose()?;

        // The acquisition boundary is deliberately after all location calls.
        let observed_time = headset_monotonic_now()?;
        let pose_time = xr_time_to_headset_timestamp(instance, evaluation_time)?;
        let predicted = pose_time > observed_time;
        let mut head = head;
        head.predicted = predicted;
        let controllers = if focused {
            let located = [left, right].map(|controller| {
                controller.map(|mut controller| {
                    controller.pose.predicted = predicted;
                    controller
                })
            });
            self.controller_hold.observe(generation, located);
            located
        } else {
            self.controller_hold.held(generation)
        };

        Ok(TrackingSnapshot {
            observed_time,
            pose_time,
            target_display_time: pose_time,
            reference_space_generation: generation,
            head,
            controllers,
        })
    }

    /// `[left, right]` aim poses in `local_space` for the menu laser. A hand
    /// whose aim pose is inactive or not located reports `None`.
    fn locate_aims(
        &self,
        session: &xr::Session<xr::Vulkan>,
        local_space: &xr::Space,
        time: xr::Time,
    ) -> [Option<crate::RigidPose>; 2] {
        let locate = |space: &xr::Space, hand: xr::Path| {
            let active = self.aim_pose.is_active(session, hand).unwrap_or(false);
            if !active {
                return None;
            }
            let location = space.locate(local_space, time).ok()?;
            let flags = location.location_flags;
            if !flags.contains(xr::SpaceLocationFlags::POSITION_VALID)
                || !flags.contains(xr::SpaceLocationFlags::ORIENTATION_VALID)
            {
                return None;
            }
            validated_rigid_pose(location.pose)
        };
        [
            locate(&self.left_aim_space, self.left_hand),
            locate(&self.right_aim_space, self.right_hand),
        ]
    }

    /// Grip poses for the overlay (the controller watch), `None` while a
    /// hand is inactive or not tracked.
    fn locate_grips(
        &self,
        _session: &xr::Session<xr::Vulkan>,
        local_space: &xr::Space,
        time: xr::Time,
    ) -> [Option<crate::RigidPose>; 2] {
        let locate = |space: &xr::Space, active: bool| {
            if !active {
                return None;
            }
            let location = space.locate(local_space, time).ok()?;
            let required = xr::SpaceLocationFlags::POSITION_VALID
                | xr::SpaceLocationFlags::ORIENTATION_VALID
                | xr::SpaceLocationFlags::POSITION_TRACKED
                | xr::SpaceLocationFlags::ORIENTATION_TRACKED;
            location
                .location_flags
                .contains(required)
                .then(|| validated_rigid_pose(location.pose))
                .flatten()
        };
        [
            locate(&self.left_space, self.left_active),
            locate(&self.right_space, self.right_active),
        ]
    }

    fn read_controller_inputs(
        &self,
        session: &xr::Session<xr::Vulkan>,
    ) -> [Option<ControllerInputSnapshot>; 2] {
        [
            self.left_active
                .then(|| self.read_hand_input(session, self.left_hand, true)),
            self.right_active
                .then(|| self.read_hand_input(session, self.right_hand, false)),
        ]
    }

    fn read_hand_input(
        &self,
        session: &xr::Session<xr::Vulkan>,
        hand: xr::Path,
        is_left: bool,
    ) -> ControllerInputSnapshot {
        let trigger = read_action_f32(&self.trigger_value, session, hand);
        let grip = read_action_f32(&self.squeeze_value, session, hand);
        let thumbstick = read_action_vec2(&self.thumbstick, session, hand);
        let mut pressed = 0_u16;
        let mut touched = 0_u16;

        if is_left {
            if read_action_bool(&self.x_click, session, hand) {
                pressed |= touch_plus_buttons::X as u16;
            }
            if read_action_bool(&self.y_click, session, hand) {
                pressed |= touch_plus_buttons::Y as u16;
            }
            if read_action_bool(&self.menu_click, session, hand) {
                pressed |= touch_plus_buttons::MENU as u16;
            }
            if read_action_bool(&self.x_touch, session, hand) {
                touched |= touch_plus_buttons::X as u16;
            }
            if read_action_bool(&self.y_touch, session, hand) {
                touched |= touch_plus_buttons::Y as u16;
            }
        } else {
            if read_action_bool(&self.a_click, session, hand) {
                pressed |= touch_plus_buttons::A as u16;
            }
            if read_action_bool(&self.b_click, session, hand) {
                pressed |= touch_plus_buttons::B as u16;
            }
            if read_action_bool(&self.a_touch, session, hand) {
                touched |= touch_plus_buttons::A as u16;
            }
            if read_action_bool(&self.b_touch, session, hand) {
                touched |= touch_plus_buttons::B as u16;
            }
        }
        if trigger >= 0.75 {
            pressed |= touch_plus_buttons::TRIGGER_CLICK as u16;
        }
        if grip >= 0.75 {
            pressed |= touch_plus_buttons::GRIP_CLICK as u16;
        }
        if read_action_bool(&self.thumbstick_click, session, hand) {
            pressed |= touch_plus_buttons::THUMBSTICK_CLICK as u16;
        }
        if read_action_bool(&self.trigger_touch, session, hand) || trigger >= 0.05 {
            touched |= touch_plus_buttons::TRIGGER_CLICK as u16;
        }
        if grip >= 0.05 {
            touched |= touch_plus_buttons::GRIP_CLICK as u16;
        }
        if read_action_bool(&self.thumbstick_touch, session, hand) {
            touched |= touch_plus_buttons::THUMBSTICK_CLICK as u16;
        }
        if read_action_bool(&self.thumbrest_touch, session, hand) {
            touched |= touch_plus_buttons::THUMBREST as u16;
        }
        touched |= pressed;

        ControllerInputSnapshot {
            buttons_pressed: pressed,
            buttons_touched: touched,
            trigger,
            grip,
            thumbstick,
        }
    }

    fn apply_haptic(&self, session: &xr::Session<xr::Vulkan>, pulse: HapticPulse) {
        let hand = if pulse.controller_id == ControllerId::LEFT {
            self.left_hand
        } else if pulse.controller_id == ControllerId::RIGHT {
            self.right_hand
        } else {
            return;
        };
        if !pulse.amplitude.is_finite() || pulse.amplitude <= 0.0 {
            let _ = self.haptic_out.stop_feedback(session, hand);
            return;
        }
        let duration = if pulse.duration_ns == 0 {
            xr::Duration::from_nanos(-1)
        } else {
            xr::Duration::from_nanos(
                i64::try_from(pulse.duration_ns)
                    .unwrap_or(i64::MAX)
                    .clamp(1_000_000, 2_000_000_000),
            )
        };
        let frequency = if pulse.frequency_hz.is_finite() && pulse.frequency_hz > 0.0 {
            pulse.frequency_hz
        } else {
            xr::FREQUENCY_UNSPECIFIED
        };
        let vibration = xr::HapticVibration::new()
            .duration(duration)
            .frequency(frequency)
            .amplitude(pulse.amplitude.clamp(0.0, 1.0));
        let _ = self.haptic_out.apply_feedback(session, hand, &vibration);
    }

    fn refresh_profiles(
        &mut self,
        instance: &xr::Instance,
        session: &xr::Session<xr::Vulkan>,
        report: &mut BootstrapReport,
    ) -> Result<(), BootstrapError> {
        let left_profile = session
            .current_interaction_profile(self.left_hand)
            .map_err(|error| BootstrapError::new("query left interaction profile", error))?;
        let right_profile = session
            .current_interaction_profile(self.right_hand)
            .map_err(|error| BootstrapError::new("query right interaction profile", error))?;

        if left_profile != self.left_profile {
            report.left_interaction_profile = path_name(instance, left_profile)?;
            log::info!(
                "M6 left interaction profile={}",
                report
                    .left_interaction_profile
                    .as_deref()
                    .unwrap_or("<none>")
            );
            self.left_profile = left_profile;
        }
        if right_profile != self.right_profile {
            report.right_interaction_profile = path_name(instance, right_profile)?;
            log::info!(
                "M6 right interaction profile={}",
                report
                    .right_interaction_profile
                    .as_deref()
                    .unwrap_or("<none>")
            );
            self.right_profile = right_profile;
        }
        Ok(())
    }
}

fn locate_pose_sample(
    space: &xr::Space,
    local_space: &xr::Space,
    evaluation_time: xr::Time,
) -> Result<PoseSample, BootstrapError> {
    let (location, velocity) = space
        .relate(local_space, evaluation_time)
        .map_err(|error| BootstrapError::new("locate M6 OpenXR tracking space", error))?;
    let location_flags = location.location_flags;
    let velocity_flags = velocity.velocity_flags;
    let sample = canonicalize_invalid_components(PoseSample {
        pose: Pose {
            position: [
                location.pose.position.x,
                location.pose.position.y,
                location.pose.position.z,
            ],
            orientation: [
                location.pose.orientation.x,
                location.pose.orientation.y,
                location.pose.orientation.z,
                location.pose.orientation.w,
            ],
            linear_velocity: [
                velocity.linear_velocity.x,
                velocity.linear_velocity.y,
                velocity.linear_velocity.z,
            ],
            angular_velocity: [
                velocity.angular_velocity.x,
                velocity.angular_velocity.y,
                velocity.angular_velocity.z,
            ],
        },
        validity: PoseValidity {
            position: component_state(
                location_flags.contains(xr::SpaceLocationFlags::POSITION_VALID),
                location_flags.contains(xr::SpaceLocationFlags::POSITION_TRACKED),
            ),
            orientation: component_state(
                location_flags.contains(xr::SpaceLocationFlags::ORIENTATION_VALID),
                location_flags.contains(xr::SpaceLocationFlags::ORIENTATION_TRACKED),
            ),
            linear_velocity_valid: velocity_flags.contains(xr::SpaceVelocityFlags::LINEAR_VALID),
            angular_velocity_valid: velocity_flags.contains(xr::SpaceVelocityFlags::ANGULAR_VALID),
        },
        predicted: false,
    });
    if !pose_sample_is_well_formed(sample) {
        return Err(BootstrapError::new(
            "validate M6 OpenXR tracking pose",
            "runtime returned non-finite components or a non-normalized valid orientation",
        ));
    }
    Ok(sample)
}

/// Supported and current display refresh rates (`XR_FB_display_refresh_rate`).
/// Head pose at `time`, when the runtime tracks it.
fn locate_head(
    view_space: &xr::Space,
    local_space: &xr::Space,
    time: xr::Time,
) -> Option<crate::RigidPose> {
    view_space
        .locate(local_space, time)
        .ok()
        .filter(|location| {
            location.location_flags.contains(
                xr::SpaceLocationFlags::POSITION_VALID | xr::SpaceLocationFlags::ORIENTATION_VALID,
            )
        })
        .and_then(|location| validated_rigid_pose(location.pose))
}

fn query_display_refresh(session: &xr::Session<xr::Vulkan>) -> DisplayRefresh {
    let rates = session
        .enumerate_display_refresh_rates()
        .unwrap_or_else(|error| {
            log::warn!("OpenXR display refresh rates unavailable: {error}");
            Vec::new()
        });
    let current = session.get_display_refresh_rate().unwrap_or(0.0);
    let refresh = DisplayRefresh::new(current, &rates);
    log::info!(
        "OpenXR display refresh rate: current={} Hz supported={:?}",
        refresh.current_hz,
        refresh.supported()
    );
    refresh
}

/// Asks the runtime for `requested` Hz when it is supported and not current.
/// The change is confirmed later by `DisplayRefreshRateChangedFB`.
fn request_display_refresh(
    session: &xr::Session<xr::Vulkan>,
    refresh: &mut DisplayRefresh,
    requested: f32,
) {
    let Some(rate) = refresh.matching(requested) else {
        return;
    };
    if (rate - refresh.current_hz).abs() < 0.5 {
        return;
    }
    match session.request_display_refresh_rate(rate) {
        Ok(()) => {
            log::info!("OpenXR display refresh rate requested: {rate} Hz");
            // Not requested again every frame while the change is pending.
            refresh.current_hz = rate;
        }
        Err(error) => log::warn!("OpenXR display refresh rate {rate} Hz refused: {error}"),
    }
}

fn validated_rigid_pose(pose: xr::Posef) -> Option<crate::RigidPose> {
    let p = [pose.position.x, pose.position.y, pose.position.z];
    let q = [
        pose.orientation.x,
        pose.orientation.y,
        pose.orientation.z,
        pose.orientation.w,
    ];
    if !p.iter().all(|v| v.is_finite()) || !q.iter().all(|v| v.is_finite()) {
        return None;
    }
    let norm = (q[0] * q[0] + q[1] * q[1] + q[2] * q[2] + q[3] * q[3]).sqrt();
    if !norm.is_finite() || !(0.9..=1.1).contains(&norm) {
        return None;
    }
    Some(crate::RigidPose {
        position: p,
        orientation: [q[0] / norm, q[1] / norm, q[2] / norm, q[3] / norm],
    })
}

/// `XR_KHR_composition_layer_color_scale_bias` multiplying by `[r, g, b, a]`.
fn scale_bias([r, g, b, a]: [f32; 4]) -> xr::sys::CompositionLayerColorScaleBiasKHR {
    xr::sys::CompositionLayerColorScaleBiasKHR {
        ty: xr::sys::CompositionLayerColorScaleBiasKHR::TYPE,
        next: ptr::null(),
        color_scale: xr::sys::Color4f { r, g, b, a },
        color_bias: xr::sys::Color4f {
            r: 0.0,
            g: 0.0,
            b: 0.0,
            a: 0.0,
        },
    }
}

fn quad_color_scale_bias(
    quad: &crate::OverlayQuad,
    fade_available: bool,
) -> Option<xr::sys::CompositionLayerColorScaleBiasKHR> {
    if !fade_available {
        return None;
    }
    crate::quad_color_scale(quad.opacity, quad.brightness).map(scale_bias)
}

fn prepare_overlay_quads<'a>(
    quads: &[crate::OverlayQuad],
    overlay_layers: &'a overlay_layers::OverlayLayers,
    overlay_specs: &[crate::OverlayLayerSpec],
    local_space: &'a xr::Space,
    biases: &'a [Option<xr::sys::CompositionLayerColorScaleBiasKHR>],
) -> Vec<xr::CompositionLayerQuad<'a, xr::Vulkan>> {
    quads
        .iter()
        .zip(biases.iter())
        .map(|(quad, bias)| {
            let mut raw = xr::CompositionLayerQuad::new()
                .layer_flags(xr::CompositionLayerFlags::BLEND_TEXTURE_SOURCE_ALPHA)
                .space(local_space)
                .eye_visibility(xr::EyeVisibility::BOTH)
                .sub_image(
                    xr::SwapchainSubImage::new()
                        .swapchain(overlay_layers.swapchain(quad.layer))
                        .image_array_index(0)
                        .image_rect(xr::Rect2Di {
                            offset: xr::Offset2Di { x: 0, y: 0 },
                            extent: xr::Extent2Di {
                                width: overlay_specs[quad.layer].width as i32,
                                height: overlay_specs[quad.layer].height as i32,
                            },
                        }),
                )
                .pose(xr_pose(quad.pose))
                .size(xr::Extent2Df {
                    width: quad.size[0],
                    height: quad.size[1],
                })
                .into_raw();
            raw.next = bias.as_ref().map_or(ptr::null(), |entry| {
                (entry as *const xr::sys::CompositionLayerColorScaleBiasKHR).cast()
            });
            // SAFETY: `raw` came from the builder above with handles valid for `'a`,
            // and `raw.next` points into `biases` whose slice lives for `'a`.
            unsafe { xr::CompositionLayerQuad::from_raw(raw) }
        })
        .collect()
}

fn xr_pose(pose: crate::RigidPose) -> xr::Posef {
    xr::Posef {
        position: xr::Vector3f {
            x: pose.position[0],
            y: pose.position[1],
            z: pose.position[2],
        },
        orientation: xr::Quaternionf {
            x: pose.orientation[0],
            y: pose.orientation[1],
            z: pose.orientation[2],
            w: pose.orientation[3],
        },
    }
}

fn read_action_bool(
    action: &xr::Action<bool>,
    session: &xr::Session<xr::Vulkan>,
    subaction: xr::Path,
) -> bool {
    action
        .state(session, subaction)
        .ok()
        .is_some_and(|state| state.is_active && state.current_state)
}

fn read_action_f32(
    action: &xr::Action<f32>,
    session: &xr::Session<xr::Vulkan>,
    subaction: xr::Path,
) -> f32 {
    action
        .state(session, subaction)
        .ok()
        .filter(|state| state.is_active && state.current_state.is_finite())
        .map_or(0.0, |state| state.current_state.clamp(0.0, 1.0))
}

fn read_action_vec2(
    action: &xr::Action<xr::Vector2f>,
    session: &xr::Session<xr::Vulkan>,
    subaction: xr::Path,
) -> [f32; 2] {
    action
        .state(session, subaction)
        .ok()
        .filter(|state| {
            state.is_active
                && state.current_state.x.is_finite()
                && state.current_state.y.is_finite()
        })
        .map_or([0.0; 2], |state| {
            [
                state.current_state.x.clamp(-1.0, 1.0),
                state.current_state.y.clamp(-1.0, 1.0),
            ]
        })
}

fn suggest_bindings(
    instance: &xr::Instance,
    profile: xr::Path,
    bindings: &[xr::Binding<'_>],
    label: &str,
) -> bool {
    match instance.suggest_interaction_profile_bindings(profile, bindings) {
        Ok(()) => {
            log::info!("M6 suggested {label} bindings");
            true
        }
        Err(error) => {
            log::warn!("M6 could not suggest {label} bindings: {error}");
            false
        }
    }
}

fn xr_path(instance: &xr::Instance, value: &str) -> Result<xr::Path, BootstrapError> {
    instance
        .string_to_path(value)
        .map_err(|error| BootstrapError::new("create M6 OpenXR path", format!("{value}: {error}")))
}

fn path_name(instance: &xr::Instance, path: xr::Path) -> Result<Option<String>, BootstrapError> {
    if path == xr::Path::NULL {
        return Ok(None);
    }
    instance
        .path_to_string(path)
        .map(Some)
        .map_err(|error| BootstrapError::new("decode M6 interaction profile path", error))
}

fn log_action_activity_transition(hand: &str, previous: bool, current: bool) {
    if previous != current {
        log::info!("M6 {hand} grip pose active={current}");
    }
}

fn create_android_instance(
    entry: &xr::Entry,
    app: &AndroidApp,
    extensions: &xr::ExtensionSet,
) -> Result<xr::Instance, BootstrapError> {
    let application_name =
        fixed_xr_name::<{ xr::sys::MAX_APPLICATION_NAME_SIZE }>("SnailXR M6 Local Tracking")?;
    let engine_name = fixed_xr_name::<{ xr::sys::MAX_ENGINE_NAME_SIZE }>("SnailXR")?;
    let extension_names = extensions.names();
    let extension_name_pointers = extension_names
        .iter()
        .map(|name| name.as_ptr().cast::<c_char>())
        .collect::<Vec<_>>();
    let enabled_extension_count = u32::try_from(extension_name_pointers.len()).map_err(|_| {
        BootstrapError::new(
            "create Android OpenXR instance",
            "enabled extension count exceeds u32",
        )
    })?;

    let android_info = xr::sys::InstanceCreateInfoAndroidKHR {
        ty: xr::sys::InstanceCreateInfoAndroidKHR::TYPE,
        next: ptr::null(),
        application_vm: app.vm_as_ptr(),
        application_activity: app.activity_as_ptr(),
    };
    let create_info = xr::sys::InstanceCreateInfo {
        ty: xr::sys::InstanceCreateInfo::TYPE,
        next: (&raw const android_info).cast(),
        create_flags: xr::sys::InstanceCreateFlags::EMPTY,
        application_info: xr::sys::ApplicationInfo {
            application_name,
            application_version: 1,
            engine_name,
            engine_version: 1,
            api_version: xr::Version::new(1, 0, 0),
        },
        enabled_api_layer_count: 0,
        enabled_api_layer_names: ptr::null(),
        enabled_extension_count,
        enabled_extension_names: extension_name_pointers.as_ptr(),
    };

    let mut handle = xr::sys::Instance::NULL;
    // SAFETY: Every pointer in `create_info` remains valid for this call. The
    // Android VM and Activity are unowned global references guaranteed by
    // `AndroidApp` to remain valid while `app` is alive.
    let result = unsafe { (entry.fp().create_instance)(&create_info, &mut handle) };
    if result != xr::sys::Result::SUCCESS {
        return Err(BootstrapError::new(
            "create Android OpenXR instance",
            format!("xrCreateInstance returned {result:?}"),
        ));
    }

    // Load the core table first so the raw handle can be destroyed if loading
    // an enabled extension table or constructing the safe wrapper fails.
    // SAFETY: `handle` was returned successfully by `xrCreateInstance` above.
    let raw_instance = unsafe { xr::raw::Instance::load(entry, handle) }
        .map_err(|error| BootstrapError::new("load OpenXR instance functions", error))?;
    // SAFETY: `handle` is valid and `extensions` is the exact set supplied to
    // `xrCreateInstance`.
    let instance_extensions =
        match unsafe { xr::InstanceExtensions::load(entry, handle, extensions) } {
            Ok(instance_extensions) => instance_extensions,
            Err(error) => {
                // SAFETY: Ownership has not yet moved into `xr::Instance`, so this
                // branch owns the only live raw instance handle.
                let _ = unsafe { (raw_instance.destroy_instance)(handle) };
                return Err(BootstrapError::new(
                    "load OpenXR extension functions",
                    error,
                ));
            }
        };
    // SAFETY: The handle and extension table were created together above, and
    // ownership of the handle moves into the returned safe wrapper.
    match unsafe { xr::Instance::from_raw(entry.clone(), handle, instance_extensions) } {
        Ok(instance) => Ok(instance),
        Err(error) => {
            // SAFETY: `from_raw` failed before taking ownership, leaving this
            // branch responsible for the valid raw handle.
            let _ = unsafe { (raw_instance.destroy_instance)(handle) };
            Err(BootstrapError::new("wrap Android OpenXR instance", error))
        }
    }
}

fn fixed_xr_name<const SIZE: usize>(value: &str) -> Result<[c_char; SIZE], BootstrapError> {
    if value.as_bytes().contains(&0) || value.len() >= SIZE {
        return Err(BootstrapError::new(
            "encode OpenXR application information",
            "name is not a valid bounded C string",
        ));
    }
    let mut encoded = [0; SIZE];
    for (destination, source) in encoded.iter_mut().zip(value.bytes()) {
        *destination = source as c_char;
    }
    Ok(encoded)
}

fn wait_for_activity_ready(app: &AndroidApp) -> Result<(), BootstrapError> {
    let resumed = Cell::new(false);
    let focused = Cell::new(false);
    let destroyed = Cell::new(false);

    while !resumed.get() || !focused.get() {
        app.poll_events(Some(Duration::from_millis(50)), |event| {
            if let PollEvent::Main(event) = event {
                match event {
                    MainEvent::InputAvailable => drain_android_input(app),
                    MainEvent::Resume { .. } => resumed.set(true),
                    MainEvent::Pause | MainEvent::Stop => resumed.set(false),
                    MainEvent::GainedFocus => focused.set(true),
                    MainEvent::LostFocus => focused.set(false),
                    MainEvent::Destroy => destroyed.set(true),
                    _ => {}
                }
            }
        });
        if destroyed.get() {
            return Err(BootstrapError::new(
                "wait for Android activity readiness",
                "activity was destroyed before it became resumed and focused",
            ));
        }
    }

    log::info!("Android activity is resumed and focused; creating OpenXR session");
    Ok(())
}

fn drain_android_input(app: &AndroidApp) {
    match app.input_events_iter() {
        Ok(mut events) => while events.next(|_| InputStatus::Unhandled) {},
        Err(error) => log::warn!("failed to drain Android input events: {error}"),
    }
}

fn select_blend_mode(
    instance: &xr::Instance,
    system: xr::SystemId,
) -> Result<xr::EnvironmentBlendMode, BootstrapError> {
    let modes = instance
        .enumerate_environment_blend_modes(system, VIEW_TYPE)
        .map_err(|error| BootstrapError::new("enumerate OpenXR blend modes", error))?;
    modes
        .iter()
        .copied()
        .find(|mode| *mode == xr::EnvironmentBlendMode::OPAQUE)
        .or_else(|| modes.first().copied())
        .ok_or_else(|| BootstrapError::new("select OpenXR blend mode", "no modes returned"))
}

fn map_session_state(state: xr::SessionState) -> SessionSignal {
    match state {
        xr::SessionState::READY => SessionSignal::Ready,
        xr::SessionState::STOPPING => SessionSignal::Stopping,
        xr::SessionState::EXITING => SessionSignal::Exiting,
        xr::SessionState::LOSS_PENDING => SessionSignal::LossPending,
        _ => SessionSignal::Other,
    }
}

fn recommended_dimensions(views: &[xr::ViewConfigurationView]) -> vk::Extent2D {
    vk::Extent2D {
        width: views
            .iter()
            .map(|view| view.recommended_image_rect_width)
            .max()
            .unwrap_or(1),
        height: views
            .iter()
            .map(|view| view.recommended_image_rect_height)
            .max()
            .unwrap_or(1),
    }
}

fn select_swapchain_format(
    session: &xr::Session<xr::Vulkan>,
) -> Result<vk::Format, BootstrapError> {
    let supported = session
        .enumerate_swapchain_formats()
        .map_err(|error| BootstrapError::new("enumerate OpenXR swapchain formats", error))?;
    const PREFERRED: [vk::Format; 4] = [
        vk::Format::R8G8B8A8_SRGB,
        vk::Format::B8G8R8A8_SRGB,
        vk::Format::R8G8B8A8_UNORM,
        vk::Format::B8G8R8A8_UNORM,
    ];
    PREFERRED
        .into_iter()
        .find(|candidate| supported.contains(&(candidate.as_raw() as u32)))
        .ok_or_else(|| {
            BootstrapError::new(
                "select OpenXR swapchain format",
                "runtime supports none of the M5 RGBA/BGRA formats",
            )
        })
}

fn create_session(
    instance: &xr::Instance,
    system: xr::SystemId,
    vulkan: &VulkanContext,
) -> Result<
    (
        xr::Session<xr::Vulkan>,
        xr::FrameWaiter,
        xr::FrameStream<xr::Vulkan>,
    ),
    BootstrapError,
> {
    // SAFETY: Every Vulkan handle was created through this OpenXR instance for
    // this system. The selected queue family owns the queue passed here, and
    // `vulkan` outlives the returned OpenXR session in `run_android`.
    unsafe {
        instance.create_session::<xr::Vulkan>(
            system,
            &xr::vulkan::SessionCreateInfo {
                instance: vulkan.instance.handle().as_raw() as _,
                physical_device: vulkan.physical_device.as_raw() as _,
                device: vulkan.device().handle().as_raw() as _,
                queue_family_index: vulkan.queue_family_index,
                queue_index: 0,
            },
        )
    }
    .map_err(|error| BootstrapError::new("create OpenXR Vulkan session", error))
}

#[derive(Clone, Copy)]
struct DecodedFrame {
    image: vk::Image,
    memory: vk::DeviceMemory,
    view: vk::ImageView,
    allocation_id: u64,
    extent: vk::Extent2D,
    memory_type_index: u32,
    projection: Option<crate::DecodedStereoProjection>,
    /// A desktop frame (UX-11): shown on the desktop layer, not projected.
    desktop: bool,
}

struct VulkanContext {
    _entry: VulkanEntry,
    instance: ash::Instance,
    device: Option<ash::Device>,
    physical_device: vk::PhysicalDevice,
    queue_family_index: u32,
    queue: vk::Queue,
    conversion_program: Option<ConversionProgram>,
    conversion_workspace: Option<ConversionWorkspace>,
    conversion_workspace_reuses: u64,
    decoded_frame: Option<DecodedFrame>,
    live_decoded_frame: Option<(u64, DecodedFrame)>,
    live_decoded_revision: u64,
    retired_live_frames: [Option<(u64, DecodedFrame)>; MAX_SWAPCHAIN_IMAGE_COUNT],
    converted_output_pool: [Option<DecodedFrame>; MAX_CONVERTED_IMAGE_COUNT],
    converted_output_count: usize,
    converted_output_allocations: u64,
    converted_output_reuses: u64,
    next_decoded_allocation_id: u64,
    decoded_output_linear: bool,
    pending_sample: Option<PendingHardwareBufferSample>,
}

impl VulkanContext {
    #[allow(clippy::missing_transmute_annotations)]
    fn create(
        instance: &xr::Instance,
        system: xr::SystemId,
        enable_android_hardware_buffer: bool,
    ) -> Result<Self, BootstrapError> {
        let requirements = instance
            .graphics_requirements::<xr::Vulkan>(system)
            .map_err(|error| BootstrapError::new("query OpenXR Vulkan requirements", error))?;
        if VULKAN_XR_VERSION < requirements.min_api_version_supported
            || VULKAN_XR_VERSION.major() > requirements.max_api_version_supported.major()
        {
            return Err(BootstrapError::new(
                "validate OpenXR Vulkan version",
                format!(
                    "Vulkan 1.1 is outside runtime range {}..{}",
                    requirements.min_api_version_supported, requirements.max_api_version_supported
                ),
            ));
        }

        // SAFETY: Android supplies the Vulkan loader. `ash::Entry` retains the
        // library for the lifetime of every function pointer derived from it.
        let vk_entry = unsafe { VulkanEntry::load() }
            .map_err(|error| BootstrapError::new("load Android Vulkan loader", error))?;
        let app_info = vk::ApplicationInfo::default()
            .application_version(1)
            .engine_version(1)
            .api_version(VULKAN_API_VERSION);
        let create_info = vk::InstanceCreateInfo::default().application_info(&app_info);

        // SAFETY: OpenXR owns the required Vulkan extension selection. The
        // pointers refer to `vk_entry` and `create_info` for the duration of
        // the call, and the resulting instance is retained below.
        let raw_instance = unsafe {
            instance.create_vulkan_instance(
                system,
                mem::transmute(vk_entry.static_fn().get_instance_proc_addr),
                &create_info as *const _ as *const _,
            )
        }
        .map_err(|error| BootstrapError::new("ask OpenXR to create Vulkan instance", error))?
        .map_err(|error| {
            BootstrapError::new("create Vulkan instance", vk::Result::from_raw(error))
        })?;

        // SAFETY: `raw_instance` was successfully created using the entry
        // directly above and remains valid until `VulkanContext::drop`.
        let vk_instance = unsafe {
            ash::Instance::load(
                vk_entry.static_fn(),
                vk::Instance::from_raw(raw_instance as _),
            )
        };
        let mut context = Self {
            _entry: vk_entry,
            instance: vk_instance,
            device: None,
            physical_device: vk::PhysicalDevice::null(),
            queue_family_index: 0,
            queue: vk::Queue::null(),
            conversion_program: None,
            conversion_workspace: None,
            conversion_workspace_reuses: 0,
            decoded_frame: None,
            live_decoded_frame: None,
            live_decoded_revision: 0,
            retired_live_frames: [None; MAX_SWAPCHAIN_IMAGE_COUNT],
            converted_output_pool: [None; MAX_CONVERTED_IMAGE_COUNT],
            converted_output_count: 0,
            converted_output_allocations: 0,
            converted_output_reuses: 0,
            next_decoded_allocation_id: 0,
            decoded_output_linear: true,
            pending_sample: None,
        };

        // SAFETY: The Vulkan instance came from `create_vulkan_instance` for
        // this exact OpenXR instance and system.
        context.physical_device = vk::PhysicalDevice::from_raw(
            unsafe {
                instance.vulkan_graphics_device(system, context.instance.handle().as_raw() as _)
            }
            .map_err(|error| BootstrapError::new("select OpenXR Vulkan device", error))?
                as _,
        );

        // SAFETY: `physical_device` belongs to `context.instance`.
        let queue_families = unsafe {
            context
                .instance
                .get_physical_device_queue_family_properties(context.physical_device)
        };
        context.queue_family_index = queue_families
            .iter()
            .position(|family| {
                family
                    .queue_flags
                    .contains(vk::QueueFlags::GRAPHICS | vk::QueueFlags::COMPUTE)
            })
            .or_else(|| {
                queue_families
                    .iter()
                    .position(|family| family.queue_flags.contains(vk::QueueFlags::GRAPHICS))
            })
            .and_then(|index| u32::try_from(index).ok())
            .ok_or_else(|| {
                BootstrapError::new("select Vulkan queue", "no graphics queue family")
            })?;

        if enable_android_hardware_buffer {
            // SAFETY: the selected physical device belongs to this instance.
            let device_extensions = unsafe {
                context
                    .instance
                    .enumerate_device_extension_properties(context.physical_device)
            }
            .map_err(|error| BootstrapError::new("enumerate Vulkan device extensions", error))?;
            let extension_available = |required: &CStr| {
                device_extensions.iter().any(|extension| {
                    // Vulkan guarantees a NUL-terminated name in this fixed
                    // array. Compare only through the first NUL.
                    extension
                        .extension_name
                        .iter()
                        .position(|byte| *byte == 0)
                        .is_some_and(|end| {
                            extension.extension_name[..=end]
                                .iter()
                                .copied()
                                .eq(required.to_bytes_with_nul().iter().copied())
                        })
                })
            };
            for required in [
                ash::android::external_memory_android_hardware_buffer::NAME,
                ash::ext::queue_family_foreign::NAME,
                ash::khr::external_semaphore_fd::NAME,
            ] {
                if !extension_available(required) {
                    return Err(BootstrapError::new(
                        "validate Vulkan device extensions",
                        format!("{} is unavailable", required.to_string_lossy()),
                    ));
                }
            }

            let mut supported_ycbcr = vk::PhysicalDeviceSamplerYcbcrConversionFeatures::default();
            let mut supported_features =
                vk::PhysicalDeviceFeatures2::default().push_next(&mut supported_ycbcr);
            // SAFETY: the selected physical device belongs to this instance.
            unsafe {
                context.instance.get_physical_device_features2(
                    context.physical_device,
                    &mut supported_features,
                );
            }
            if supported_ycbcr.sampler_ycbcr_conversion == vk::FALSE {
                return Err(BootstrapError::new(
                    "validate Vulkan device features",
                    "samplerYcbcrConversion is unavailable",
                ));
            }
        }

        let priorities = [1.0_f32];
        let queue_info = [vk::DeviceQueueCreateInfo::default()
            .queue_family_index(context.queue_family_index)
            .queue_priorities(&priorities)];
        let ahb_device_extensions = [
            ash::android::external_memory_android_hardware_buffer::NAME.as_ptr(),
            ash::ext::queue_family_foreign::NAME.as_ptr(),
            ash::khr::external_semaphore_fd::NAME.as_ptr(),
        ];
        let enabled_device_extensions: &[*const c_char] = if enable_android_hardware_buffer {
            &ahb_device_extensions
        } else {
            &[]
        };
        let mut ycbcr_feature = vk::PhysicalDeviceSamplerYcbcrConversionFeatures::default()
            .sampler_ycbcr_conversion(enable_android_hardware_buffer);
        let device_info = vk::DeviceCreateInfo::default()
            .queue_create_infos(&queue_info)
            .enabled_extension_names(enabled_device_extensions)
            .push_next(&mut ycbcr_feature);

        // SAFETY: The physical device and queue request were derived from this
        // OpenXR-selected Vulkan instance and remain alive through the call.
        let raw_device = unsafe {
            instance.create_vulkan_device(
                system,
                mem::transmute(context._entry.static_fn().get_instance_proc_addr),
                context.physical_device.as_raw() as _,
                &device_info as *const _ as *const _,
            )
        }
        .map_err(|error| BootstrapError::new("ask OpenXR to create Vulkan device", error))?
        .map_err(|error| {
            BootstrapError::new("create Vulkan device", vk::Result::from_raw(error))
        })?;

        // SAFETY: `raw_device` was created for `context.instance`; its function
        // table and owning instance remain alive in `context`.
        let device = unsafe {
            ash::Device::load(
                context.instance.fp_v1_0(),
                vk::Device::from_raw(raw_device as _),
            )
        };
        // SAFETY: The device was created with queue index zero in this family.
        context.queue = unsafe { device.get_device_queue(context.queue_family_index, 0) };
        context.device = Some(device);
        Ok(context)
    }

    fn device(&self) -> &ash::Device {
        self.device
            .as_ref()
            .expect("VulkanContext publishes only fully initialized devices")
    }

    fn replace_startup_decoded_frame(&mut self, decoded_frame: DecodedFrame) {
        if let Some(previous) = self.decoded_frame.replace(decoded_frame) {
            // SAFETY: startup conversion has completed before replacement and
            // these handles were allocated from this device.
            unsafe {
                if previous.view != vk::ImageView::null() {
                    self.device().destroy_image_view(previous.view, None);
                }
                self.device().destroy_image(previous.image, None);
                self.device().free_memory(previous.memory, None);
            }
        }
    }

    fn replace_live_decoded_frame(&mut self, decoded_frame: DecodedFrame) {
        let revision = self.live_decoded_revision.saturating_add(1);
        if let Some(previous) = self.live_decoded_frame.take() {
            let slot = self
                .retired_live_frames
                .iter_mut()
                .find(|slot| slot.is_none())
                .expect("live replacement admission reserves a retirement slot");
            *slot = Some(previous);
        }
        self.live_decoded_frame = Some((revision, decoded_frame));
        self.live_decoded_revision = revision;
    }

    /// Recycles retired frames no submitted copy reads: neither the
    /// projection renderer (`active_revisions`) nor the desktop layer.
    fn retire_unused_live_frames(&mut self, active_revisions: &[u64], desktop_revision: u64) {
        for index in 0..self.retired_live_frames.len() {
            if self.retired_live_frames[index].is_some_and(|(revision, _)| {
                !active_revisions.contains(&revision) && revision != desktop_revision
            }) {
                let (_, frame) = self.retired_live_frames[index]
                    .take()
                    .expect("checked retired frame");
                // The renderer's fence accounting proves this revision is no
                // longer read by any submitted command before recycling.
                self.recycle_decoded_frame(frame);
            }
        }
    }

    fn has_live_retirement_capacity(&self) -> bool {
        self.live_decoded_frame.is_none() || self.retired_live_frames.iter().any(Option::is_none)
    }

    fn has_converted_output_capacity(&self, _extent: vk::Extent2D) -> bool {
        self.converted_output_count < MAX_CONVERTED_IMAGE_COUNT
            || self.converted_output_pool.iter().any(Option::is_some)
    }

    fn reclaim_stale_pooled_output(&mut self, extent: vk::Extent2D) -> bool {
        let Some(slot) = self
            .converted_output_pool
            .iter_mut()
            .find(|slot| slot.is_some_and(|frame| frame.extent != extent))
        else {
            return false;
        };
        if let Some(stale) = slot.take() {
            self.destroy_decoded_frame(stale);
            return true;
        }
        false
    }

    fn destroy_decoded_frame(&mut self, frame: DecodedFrame) {
        // SAFETY: callers only pass retired/unreferenced frames owned by this device.
        unsafe {
            if frame.view != vk::ImageView::null() {
                self.device().destroy_image_view(frame.view, None);
            }
            self.device().destroy_image(frame.image, None);
            self.device().free_memory(frame.memory, None);
        }
        self.converted_output_count = self.converted_output_count.saturating_sub(1);
    }

    fn recycle_decoded_frame(&mut self, frame: DecodedFrame) {
        if let Some(slot) = self
            .converted_output_pool
            .iter_mut()
            .find(|slot| slot.is_none())
        {
            *slot = Some(frame);
        } else {
            // The explicit total bound should make this unreachable in normal
            // operation. Destroy defensively if a future caller violates it.
            self.destroy_decoded_frame(frame);
        }
    }

    fn validate_decoded_blit(&self, destination: vk::Format) -> Result<vk::Filter, BootstrapError> {
        // SAFETY: the physical device belongs to this live instance. These
        // queries inspect capabilities without retaining or modifying objects.
        let (source, target) = unsafe {
            (
                self.instance.get_physical_device_format_properties(
                    self.physical_device,
                    vk::Format::R16G16B16A16_SFLOAT,
                ),
                self.instance
                    .get_physical_device_format_properties(self.physical_device, destination),
            )
        };
        let source_required =
            vk::FormatFeatureFlags::STORAGE_IMAGE | vk::FormatFeatureFlags::BLIT_SRC;
        if !source.optimal_tiling_features.contains(source_required)
            || !target
                .optimal_tiling_features
                .contains(vk::FormatFeatureFlags::BLIT_DST)
        {
            return Err(BootstrapError::new(
                "validate decoded Vulkan blit capabilities",
                format!(
                    "RGBA storage/blit source or swapchain blit destination unsupported: source={:#x} destination={} features={:#x}",
                    source.optimal_tiling_features.as_raw(), destination.as_raw(), target.optimal_tiling_features.as_raw()
                ),
            ));
        }
        let filter = if source
            .optimal_tiling_features
            .contains(vk::FormatFeatureFlags::SAMPLED_IMAGE_FILTER_LINEAR)
        {
            vk::Filter::LINEAR
        } else {
            log::warn!(
                "M8 decoded blit source lacks SAMPLED_IMAGE_FILTER_LINEAR; falling back to NEAREST"
            );
            vk::Filter::NEAREST
        };
        let filter_name = if filter == vk::Filter::LINEAR {
            "LINEAR"
        } else {
            "NEAREST"
        };
        log::info!(
            "M8 decoded Vulkan blit capabilities passed: source={:#x} destination={} features={:#x} filter={filter_name}",
            source.optimal_tiling_features.as_raw(), destination.as_raw(), target.optimal_tiling_features.as_raw()
        );
        Ok(filter)
    }
}

impl Drop for VulkanContext {
    fn drop(&mut self) {
        // SAFETY: Context owns these handles. OpenXR and rendering objects are
        // declared after the context and therefore drop before it. Waiting for
        // idle prevents device destruction while submitted clear work remains.
        unsafe {
            if let Some(device) = self.device.take() {
                retire_device_work(&device);
                if let Some(mut pending) = self.pending_sample.take() {
                    pending.resources.completed = true;
                    drop(pending);
                }
                if let Some(workspace) = self.conversion_workspace.take() {
                    workspace.destroy(&device);
                }
                if let Some(program) = self.conversion_program.take() {
                    program.destroy(&device);
                }
                if let Some(decoded_frame) = self.decoded_frame.take() {
                    if decoded_frame.view != vk::ImageView::null() {
                        device.destroy_image_view(decoded_frame.view, None);
                    }
                    device.destroy_image(decoded_frame.image, None);
                    device.free_memory(decoded_frame.memory, None);
                }
                if let Some((_, decoded_frame)) = self.live_decoded_frame.take() {
                    if decoded_frame.view != vk::ImageView::null() {
                        device.destroy_image_view(decoded_frame.view, None);
                    }
                    device.destroy_image(decoded_frame.image, None);
                    device.free_memory(decoded_frame.memory, None);
                }
                for retired in &mut self.retired_live_frames {
                    if let Some((_, frame)) = retired.take() {
                        if frame.view != vk::ImageView::null() {
                            device.destroy_image_view(frame.view, None);
                        }
                        device.destroy_image(frame.image, None);
                        device.free_memory(frame.memory, None);
                    }
                }
                for pooled in &mut self.converted_output_pool {
                    if let Some(frame) = pooled.take() {
                        if frame.view != vk::ImageView::null() {
                            device.destroy_image_view(frame.view, None);
                        }
                        device.destroy_image(frame.image, None);
                        device.free_memory(frame.memory, None);
                    }
                }
                device.destroy_device(None);
            }
            self.instance.destroy_instance(None);
        }
    }
}

struct SyntheticRenderer {
    device: ash::Device,
    queue: vk::Queue,
    render_pass: vk::RenderPass,
    command_pool: vk::CommandPool,
    framebuffers: Vec<vk::Framebuffer>,
    image_views: Vec<vk::ImageView>,
    images: Vec<vk::Image>,
    commands: Vec<vk::CommandBuffer>,
    fences: Vec<vk::Fence>,
    decoded_source_revisions: Vec<u64>,
    decoded_blit_filter: vk::Filter,
    dimensions: vk::Extent2D,
    view_count: u32,
    /// SSW mesh warp (PR-8); `None` when it could not be built or failed.
    ssw_warp: Option<crate::ssw_warp::SswWarpProgram>,
}

impl SyntheticRenderer {
    #[allow(clippy::too_many_arguments)]
    fn create(
        device: &ash::Device,
        queue: vk::Queue,
        queue_family_index: u32,
        format: vk::Format,
        dimensions: vk::Extent2D,
        view_count: u32,
        images: &[vk::Image],
        decoded_blit_filter: vk::Filter,
    ) -> Result<Self, BootstrapError> {
        // SAFETY: All Vulkan objects below are created on `device`, their
        // referenced stack slices live through each call, and the partially
        // built owner cleans up every successfully created handle on error.
        unsafe {
            let attachment = [vk::AttachmentDescription::default()
                .format(format)
                .samples(vk::SampleCountFlags::TYPE_1)
                .load_op(vk::AttachmentLoadOp::CLEAR)
                .store_op(vk::AttachmentStoreOp::STORE)
                .initial_layout(vk::ImageLayout::UNDEFINED)
                .final_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)];
            let color_reference = [vk::AttachmentReference {
                attachment: 0,
                layout: vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL,
            }];
            let subpass = [vk::SubpassDescription::default()
                .pipeline_bind_point(vk::PipelineBindPoint::GRAPHICS)
                .color_attachments(&color_reference)];
            let dependency = [vk::SubpassDependency::default()
                .src_subpass(vk::SUBPASS_EXTERNAL)
                .dst_subpass(0)
                .src_stage_mask(vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT)
                .dst_stage_mask(vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT)
                .dst_access_mask(vk::AccessFlags::COLOR_ATTACHMENT_WRITE)];
            let render_pass = device
                .create_render_pass(
                    &vk::RenderPassCreateInfo::default()
                        .attachments(&attachment)
                        .subpasses(&subpass)
                        .dependencies(&dependency),
                    None,
                )
                .map_err(|error| BootstrapError::new("create Vulkan render pass", error))?;

            let mut renderer = Self {
                device: device.clone(),
                queue,
                render_pass,
                command_pool: vk::CommandPool::null(),
                framebuffers: Vec::with_capacity(images.len()),
                image_views: Vec::with_capacity(images.len()),
                images: images.to_vec(),
                commands: Vec::new(),
                fences: Vec::with_capacity(images.len()),
                decoded_source_revisions: vec![0; images.len()],
                decoded_blit_filter,
                dimensions,
                view_count,
                ssw_warp: None,
            };

            for image in images {
                let image_view = device
                    .create_image_view(
                        &vk::ImageViewCreateInfo::default()
                            .image(*image)
                            .view_type(vk::ImageViewType::TYPE_2D_ARRAY)
                            .format(format)
                            .subresource_range(vk::ImageSubresourceRange {
                                aspect_mask: vk::ImageAspectFlags::COLOR,
                                base_mip_level: 0,
                                level_count: 1,
                                base_array_layer: 0,
                                layer_count: view_count,
                            }),
                        None,
                    )
                    .map_err(|error| BootstrapError::new("create Vulkan image view", error))?;
                renderer.image_views.push(image_view);
                let attachments = [image_view];
                let framebuffer = device
                    .create_framebuffer(
                        &vk::FramebufferCreateInfo::default()
                            .render_pass(render_pass)
                            .attachments(&attachments)
                            .width(dimensions.width)
                            .height(dimensions.height)
                            .layers(view_count),
                        None,
                    )
                    .map_err(|error| BootstrapError::new("create Vulkan framebuffer", error))?;
                renderer.framebuffers.push(framebuffer);
            }

            renderer.command_pool = device
                .create_command_pool(
                    &vk::CommandPoolCreateInfo::default()
                        .queue_family_index(queue_family_index)
                        .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER),
                    None,
                )
                .map_err(|error| BootstrapError::new("create Vulkan command pool", error))?;
            renderer.commands = device
                .allocate_command_buffers(
                    &vk::CommandBufferAllocateInfo::default()
                        .command_pool(renderer.command_pool)
                        .command_buffer_count(images.len() as u32),
                )
                .map_err(|error| BootstrapError::new("allocate Vulkan command buffers", error))?;
            for _ in images {
                renderer.fences.push(
                    device
                        .create_fence(
                            &vk::FenceCreateInfo::default().flags(vk::FenceCreateFlags::SIGNALED),
                            None,
                        )
                        .map_err(|error| BootstrapError::new("create Vulkan fence", error))?,
                );
            }
            Ok(renderer)
        }
    }

    fn submit(
        &mut self,
        image_index: usize,
        frame: SyntheticFrame,
        draw_pattern: bool,
    ) -> Result<(), BootstrapError> {
        let command = *self.commands.get(image_index).ok_or_else(|| {
            BootstrapError::new(
                "render synthetic frame",
                "swapchain image index is out of bounds",
            )
        })?;
        let framebuffer = *self.framebuffers.get(image_index).ok_or_else(|| {
            BootstrapError::new(
                "render synthetic frame",
                "framebuffer index is out of bounds",
            )
        })?;
        let fence = *self.fences.get(image_index).ok_or_else(|| {
            BootstrapError::new("render synthetic frame", "fence index is out of bounds")
        })?;
        let color = vk::ClearValue {
            color: vk::ClearColorValue {
                float32: [0.015, 0.02, 0.035, 1.0],
            },
        };
        let clear_values = [color];

        // SAFETY: The command buffer, framebuffer, fence, render pass, and
        // queue belong to `self.device`. OpenXR has completed wait_image before
        // this call. The per-image fence prevents re-recording in-flight work.
        unsafe {
            self.device
                .wait_for_fences(&[fence], true, u64::MAX)
                .map_err(|error| BootstrapError::new("wait Vulkan clear fence", error))?;
            self.decoded_source_revisions[image_index] = 0;
            self.device
                .reset_fences(&[fence])
                .map_err(|error| BootstrapError::new("reset Vulkan clear fence", error))?;
            self.device
                .reset_command_buffer(command, vk::CommandBufferResetFlags::empty())
                .map_err(|error| BootstrapError::new("reset Vulkan command buffer", error))?;
            self.device
                .begin_command_buffer(
                    command,
                    &vk::CommandBufferBeginInfo::default()
                        .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
                )
                .map_err(|error| BootstrapError::new("begin Vulkan command buffer", error))?;
            self.device.cmd_begin_render_pass(
                command,
                &vk::RenderPassBeginInfo::default()
                    .render_pass(self.render_pass)
                    .framebuffer(framebuffer)
                    .render_area(vk::Rect2D {
                        offset: vk::Offset2D { x: 0, y: 0 },
                        extent: self.dimensions,
                    })
                    .clear_values(&clear_values),
                vk::SubpassContents::INLINE,
            );
            if draw_pattern {
                let pattern = SyntheticPattern::new(frame);
                for rect in pattern.rects() {
                    let attachments = [vk::ClearAttachment::default()
                        .aspect_mask(vk::ImageAspectFlags::COLOR)
                        .color_attachment(0)
                        .clear_value(pattern_clear_value(rect.color))];
                    let rects = [self.map_pattern_rect(*rect)];
                    self.device
                        .cmd_clear_attachments(command, &attachments, &rects);
                }
            }
            self.device.cmd_end_render_pass(command);
            self.device
                .end_command_buffer(command)
                .map_err(|error| BootstrapError::new("end Vulkan command buffer", error))?;
            let commands = [command];
            let submissions = [vk::SubmitInfo::default().command_buffers(&commands)];
            self.device
                .queue_submit(self.queue, &submissions, fence)
                .map_err(|error| BootstrapError::new("submit Vulkan clear frame", error))?;
        }
        Ok(())
    }

    fn submit_decoded(
        &mut self,
        image_index: usize,
        decoded: DecodedFrame,
        source_revision: u64,
    ) -> Result<(), BootstrapError> {
        let command = *self.commands.get(image_index).ok_or_else(|| {
            BootstrapError::new(
                "present decoded frame",
                "swapchain image index is out of bounds",
            )
        })?;
        let destination = *self.images.get(image_index).ok_or_else(|| {
            BootstrapError::new(
                "present decoded frame",
                "swapchain Vulkan image index is out of bounds",
            )
        })?;
        let fence = *self.fences.get(image_index).ok_or_else(|| {
            BootstrapError::new("present decoded frame", "fence index is out of bounds")
        })?;
        let color_range = vk::ImageSubresourceRange {
            aspect_mask: vk::ImageAspectFlags::COLOR,
            base_mip_level: 0,
            level_count: 1,
            base_array_layer: 0,
            layer_count: self.view_count,
        };

        // SAFETY: OpenXR completed wait_image for `destination`; source
        // conversion completed before the session started. Per-image fences
        // prevent command reuse while a prior blit remains in flight.
        unsafe {
            self.device
                .wait_for_fences(&[fence], true, u64::MAX)
                .map_err(|error| BootstrapError::new("wait Vulkan decoded fence", error))?;
            self.decoded_source_revisions[image_index] = 0;
            self.device
                .reset_fences(&[fence])
                .map_err(|error| BootstrapError::new("reset Vulkan decoded fence", error))?;
            self.device
                .reset_command_buffer(command, vk::CommandBufferResetFlags::empty())
                .map_err(|error| BootstrapError::new("reset Vulkan decoded command", error))?;
            self.device
                .begin_command_buffer(
                    command,
                    &vk::CommandBufferBeginInfo::default()
                        .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
                )
                .map_err(|error| BootstrapError::new("begin Vulkan decoded command", error))?;
            let acquire = vk::ImageMemoryBarrier::default()
                .src_access_mask(vk::AccessFlags::empty())
                .dst_access_mask(vk::AccessFlags::TRANSFER_WRITE)
                .old_layout(vk::ImageLayout::UNDEFINED)
                .new_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
                .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .image(destination)
                .subresource_range(color_range);
            self.device.cmd_pipeline_barrier(
                command,
                vk::PipelineStageFlags::TOP_OF_PIPE,
                vk::PipelineStageFlags::TRANSFER,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                &[acquire],
            );
            let source_subresource = vk::ImageSubresourceLayers {
                aspect_mask: vk::ImageAspectFlags::COLOR,
                mip_level: 0,
                base_array_layer: 0,
                layer_count: 1,
            };
            let source_offsets = [
                vk::Offset3D { x: 0, y: 0, z: 0 },
                vk::Offset3D {
                    x: decoded.extent.width as i32,
                    y: decoded.extent.height as i32,
                    z: 1,
                },
            ];
            let destination_offsets = [
                vk::Offset3D { x: 0, y: 0, z: 0 },
                vk::Offset3D {
                    x: self.dimensions.width as i32,
                    y: self.dimensions.height as i32,
                    z: 1,
                },
            ];
            let blit = |layer| vk::ImageBlit {
                src_subresource: source_subresource,
                src_offsets: if let Some(projection) = decoded.projection {
                    let (x0, x1) = projection
                        .source_x_range(layer as usize, decoded.extent.width)
                        .expect("two controlled eye crops");
                    [
                        vk::Offset3D { x: x0, y: 0, z: 0 },
                        vk::Offset3D {
                            x: x1,
                            y: decoded.extent.height as i32,
                            z: 1,
                        },
                    ]
                } else {
                    source_offsets
                },
                dst_subresource: vk::ImageSubresourceLayers {
                    aspect_mask: vk::ImageAspectFlags::COLOR,
                    mip_level: 0,
                    base_array_layer: layer,
                    layer_count: 1,
                },
                dst_offsets: destination_offsets,
            };
            let blits = [blit(0), blit(1)];
            self.device.cmd_blit_image(
                command,
                decoded.image,
                vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                destination,
                vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                &blits,
                self.decoded_blit_filter,
            );
            let release = vk::ImageMemoryBarrier::default()
                .src_access_mask(vk::AccessFlags::TRANSFER_WRITE)
                .dst_access_mask(vk::AccessFlags::COLOR_ATTACHMENT_READ)
                .old_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
                .new_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)
                .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .image(destination)
                .subresource_range(color_range);
            self.device.cmd_pipeline_barrier(
                command,
                vk::PipelineStageFlags::TRANSFER,
                vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                &[release],
            );
            self.device
                .end_command_buffer(command)
                .map_err(|error| BootstrapError::new("end Vulkan decoded command", error))?;
            let commands = [command];
            self.device
                .queue_submit(
                    self.queue,
                    &[vk::SubmitInfo::default().command_buffers(&commands)],
                    fence,
                )
                .map_err(|error| BootstrapError::new("submit Vulkan decoded frame", error))?;
            self.decoded_source_revisions[image_index] = source_revision;
        }
        Ok(())
    }

    /// SSW (PR-8): draws `decoded` mesh-warped by `warp` instead of
    /// blitting it. Returns `false` (nothing recorded) when the warp cannot
    /// apply to this frame, so the caller blits as before.
    fn submit_warped(
        &mut self,
        image_index: usize,
        decoded: DecodedFrame,
        source_revision: u64,
        warp: &crate::SswWarp,
    ) -> Result<bool, BootstrapError> {
        let Some(projection) = decoded.projection else {
            return Ok(false);
        };
        let shape = warp.field.shape();
        let eye_x = [0_usize, 1].map(|eye| projection.source_x_range(eye, decoded.extent.width));
        let [Some(left), Some(right)] = eye_x else {
            return Ok(false);
        };
        let block = u32::from(shape.block_px());
        let covers = |eye: (i32, i32)| {
            let width = (eye.1 - eye.0).max(0) as u32;
            width.div_ceil(block) == u32::from(shape.grid_w())
                && decoded.extent.height.div_ceil(block) == u32::from(shape.grid_h())
        };
        if self.ssw_warp.is_none() || !covers(left) || !covers(right) {
            return Ok(false);
        }
        let command = self.commands[image_index];
        let fence = self.fences[image_index];
        // SAFETY: OpenXR completed wait_image for this swapchain image; the
        // per-image fence guarantees the command buffer and the warp slot of
        // this image are idle; `decoded` stays alive (and in
        // TRANSFER_SRC_OPTIMAL) while its revision is recorded below.
        unsafe {
            self.device
                .wait_for_fences(&[fence], true, u64::MAX)
                .map_err(|error| BootstrapError::new("wait Vulkan warp fence", error))?;
            self.decoded_source_revisions[image_index] = 0;
            self.device
                .reset_command_buffer(command, vk::CommandBufferResetFlags::empty())
                .map_err(|error| BootstrapError::new("reset Vulkan warp command", error))?;
            self.device
                .begin_command_buffer(
                    command,
                    &vk::CommandBufferBeginInfo::default()
                        .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
                )
                .map_err(|error| BootstrapError::new("begin Vulkan warp command", error))?;
            let program = self.ssw_warp.as_mut().expect("checked above");
            let recorded = program.record(
                command,
                image_index,
                crate::ssw_warp::WarpSource {
                    source_id: decoded.allocation_id,
                    image: decoded.image,
                    image_view: decoded.view,
                    extent: decoded.extent,
                    eye_x: [left, right],
                },
                &warp.field,
                warp.ratio,
            );
            let previous_us = match recorded {
                Ok(previous_us) => previous_us,
                Err(error) => {
                    // Nothing was submitted: drop the warp for good and let
                    // the caller blit (the command buffer is reset next use).
                    log::error!("SSW warp disabled: {error}");
                    let _ = self.device.end_command_buffer(command);
                    self.ssw_warp = None;
                    return Ok(false);
                }
            };
            self.device
                .end_command_buffer(command)
                .map_err(|error| BootstrapError::new("end Vulkan warp command", error))?;
            self.device
                .reset_fences(&[fence])
                .map_err(|error| BootstrapError::new("reset Vulkan warp fence", error))?;
            let commands = [command];
            self.device
                .queue_submit(
                    self.queue,
                    &[vk::SubmitInfo::default().command_buffers(&commands)],
                    fence,
                )
                .map_err(|error| BootstrapError::new("submit Vulkan warp frame", error))?;
            self.decoded_source_revisions[image_index] = source_revision;
            if let Some(us) = previous_us {
                warp.gpu_us
                    .store(us.min(u32::MAX - 1), std::sync::atomic::Ordering::Relaxed);
            }
        }
        Ok(true)
    }

    fn poll_completed_decoded_sources(&mut self) -> Result<(), BootstrapError> {
        for (index, revision) in self.decoded_source_revisions.iter_mut().enumerate() {
            if *revision == 0 {
                continue;
            }
            // SAFETY: the fence at this index belongs to this renderer.
            let ready = unsafe { self.device.get_fence_status(self.fences[index]) }
                .map_err(|error| BootstrapError::new("poll decoded source fence", error))?;
            if ready {
                *revision = 0;
            }
        }
        Ok(())
    }

    fn map_pattern_rect(&self, rect: PatternRect) -> vk::ClearRect {
        let width = u64::from(self.dimensions.width);
        let height = u64::from(self.dimensions.height);
        let left = u64::from(rect.x) * width / u64::from(NORMALIZED_EXTENT);
        let top = u64::from(rect.y) * height / u64::from(NORMALIZED_EXTENT);
        let right = u64::from(rect.x + rect.width) * width / u64::from(NORMALIZED_EXTENT);
        let bottom = u64::from(rect.y + rect.height) * height / u64::from(NORMALIZED_EXTENT);

        vk::ClearRect::default()
            .rect(vk::Rect2D {
                offset: vk::Offset2D {
                    x: left as i32,
                    y: top as i32,
                },
                extent: vk::Extent2D {
                    width: right.saturating_sub(left).max(1) as u32,
                    height: bottom.saturating_sub(top).max(1) as u32,
                },
            })
            .base_array_layer(0)
            .layer_count(self.view_count)
    }
}

fn pattern_clear_value(color: PatternColor) -> vk::ClearValue {
    let float32 = match color {
        PatternColor::Checker => [0.78, 0.82, 0.88, 1.0],
        PatternColor::MovingMarker => [1.0, 0.08, 0.03, 1.0],
        PatternColor::FrameBitZero => [0.02, 0.12, 0.03, 1.0],
        PatternColor::FrameBitOne => [0.05, 1.0, 0.16, 1.0],
        PatternColor::TimeBitZero => [0.02, 0.04, 0.14, 1.0],
        PatternColor::TimeBitOne => [0.05, 0.35, 1.0, 1.0],
    };
    vk::ClearValue {
        color: vk::ClearColorValue { float32 },
    }
}

impl Drop for SyntheticRenderer {
    fn drop(&mut self) {
        // SAFETY: `SyntheticRenderer` owns all listed handles, and its borrowed
        // device outlives it. Waiting for idle makes teardown safe even when
        // Android destroys the activity immediately after queue submission.
        unsafe {
            let _ = self.device.device_wait_idle();
            self.ssw_warp = None;
            for fence in self.fences.drain(..) {
                self.device.destroy_fence(fence, None);
            }
            if self.command_pool != vk::CommandPool::null() {
                self.device.destroy_command_pool(self.command_pool, None);
            }
            for framebuffer in self.framebuffers.drain(..) {
                self.device.destroy_framebuffer(framebuffer, None);
            }
            for image_view in self.image_views.drain(..) {
                self.device.destroy_image_view(image_view, None);
            }
            self.device.destroy_render_pass(self.render_pass, None);
        }
    }
}
