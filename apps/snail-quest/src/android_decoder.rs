//! Bounded Android MediaCodec adapter with byte-buffer and native Surface sinks.

use std::ffi::CStr;
use std::ptr::NonNull;
use std::time::{Duration, Instant};

use snail_codec::{
    AccessUnitDependency, AccessUnitMetadata, DecodedOutput, DecoderConfiguration, DecoderEvent,
    DecoderSnapshot, DrainAdmission, FlushReport, InputAdmission, OutputDisposition, VideoCodec,
    VideoDecoderBackend,
};
use snail_core::{ClockDomain, FrameId, TimestampNs};

use crate::avc_fixture::{access_units, ACCESS_UNIT_COUNT, BYTES};

const AVC_MIME: &CStr = c"video/avc";
const HEVC_MIME: &CStr = c"video/hevc";
const KEY_MIME: &CStr = c"mime";

const fn mime_for(codec: VideoCodec) -> &'static CStr {
    match codec {
        VideoCodec::Avc => AVC_MIME,
        VideoCodec::Hevc => HEVC_MIME,
    }
}
const KEY_WIDTH: &CStr = c"width";
const KEY_HEIGHT: &CStr = c"height";
const KEY_MAX_INPUT_SIZE: &CStr = c"max-input-size";
/// `MediaFormat.KEY_LOW_LATENCY` (API 30+): decoder emits each access unit as
/// soon as it is decoded instead of filling its internal pipeline first.
const KEY_LOW_LATENCY: &CStr = c"low-latency";
/// Qualcomm Codec2 vendor extension used by Snapdragon XR2 decoders
/// (`c2.qti.avc.decoder` / `c2.qti.hevc.decoder`). It disables the vendor
/// output-batching path that otherwise holds 1-2 decoded frames even with a
/// zero-reorder bitstream.
const KEY_QTI_LOW_LATENCY: &CStr = c"vendor.qti-ext-dec-low-latency.enable";
/// `MediaFormat.KEY_PRIORITY`: 0 = realtime (the codec must keep up with
/// the stream) instead of best-effort scheduling.
const KEY_PRIORITY: &CStr = c"priority";
/// `MediaFormat.KEY_OPERATING_RATE`: asks the codec to clock for this frame
/// rate so the DSP does not start each streaming frame from a low DVFS state.
const KEY_OPERATING_RATE: &CStr = c"operating-rate";
const REALTIME_PRIORITY: i32 = 0;
/// Above the 120 Hz Quest 3S maximum so decode clocks never throttle.
const LOW_LATENCY_OPERATING_RATE: i32 = 240;
const INPUT_CAPACITY: usize = 8;
const OUTPUT_CAPACITY: usize = 8;
const PENDING_CAPACITY: usize = 32;
const PROBE_TIMEOUT: Duration = Duration::from_secs(3);
const PROBE_POLL_PAUSE: Duration = Duration::from_micros(100);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct InputLease {
    generation: u32,
    slot: u8,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct OutputLease {
    generation: u32,
    slot: u8,
}

#[derive(Clone, Copy)]
struct NativeInput {
    index: usize,
    pointer: NonNull<u8>,
    capacity: usize,
}

#[derive(Clone, Copy)]
struct PendingMetadata {
    presentation_time_us: i64,
    metadata: AccessUnitMetadata,
}

#[derive(Clone, Copy)]
struct NativeOutput {
    index: usize,
    presentation_time_us: i64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum AndroidDecoderError {
    AlreadyConfigured,
    NotConfigured,
    #[allow(dead_code)]
    UnsupportedCodec,
    ConfigurationOutOfRange,
    FormatCreationFailed,
    CodecCreationFailed,
    ConfigureFailed(i32),
    StartFailed(i32),
    InvalidLease,
    InputBufferUnavailable,
    AccessUnitTooLarge,
    CorrelationCapacityExhausted,
    QueueInputFailed(i32),
    UnexpectedInputStatus(isize),
    UnexpectedOutputStatus(isize),
    InvalidOutputSize,
    MissingOutputMetadata,
    OutputFormatUnavailable,
    InvalidOutputFormat,
    ReleaseOutputFailed(i32),
    SurfaceDispositionUnavailable,
    FlushFailed(i32),
    StopFailed(i32),
    DeleteFailed(i32),
    GenerationExhausted,
    ProbeTimedOut,
    FixtureInvalid,
}

/// Creates one hardware decoder for `configuration.codec()` and configures it;
/// the codec is deleted on failure so any fallback starts from a clean handle.
fn create_configured_codec(
    configuration: DecoderConfiguration,
    low_latency: bool,
    window: *mut ndk_sys::ANativeWindow,
) -> Result<NonNull<ndk_sys::AMediaCodec>, AndroidDecoderError> {
    let mime = mime_for(configuration.codec());
    let format = Format::new(configuration, low_latency)?;
    // SAFETY: permanent MIME string; returned pointer is checked.
    let codec = unsafe { ndk_sys::AMediaCodec_createDecoderByType(mime.as_ptr()) };
    let codec = NonNull::new(codec).ok_or(AndroidDecoderError::CodecCreationFailed)?;
    // SAFETY: codec/format are live; the optional window belongs to the
    // retained reader. A null window retains the byte-buffer probe path.
    let configure_status = unsafe {
        ndk_sys::AMediaCodec_configure(
            codec.as_ptr(),
            format.0.as_ptr(),
            window,
            std::ptr::null_mut(),
            0,
        )
    };
    if configure_status != ndk_sys::media_status_t::AMEDIA_OK {
        // SAFETY: codec ownership has not escaped.
        unsafe { ndk_sys::AMediaCodec_delete(codec.as_ptr()) };
        return Err(AndroidDecoderError::ConfigureFailed(configure_status.0));
    }
    Ok(codec)
}

impl core::fmt::Display for AndroidDecoderError {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(formatter, "Android decoder error: {self:?}")
    }
}

struct Format(NonNull<ndk_sys::AMediaFormat>);

impl Format {
    fn new(
        configuration: DecoderConfiguration,
        low_latency_hints: bool,
    ) -> Result<Self, AndroidDecoderError> {
        let width = i32::try_from(configuration.coded_width())
            .map_err(|_| AndroidDecoderError::ConfigurationOutOfRange)?;
        let height = i32::try_from(configuration.coded_height())
            .map_err(|_| AndroidDecoderError::ConfigurationOutOfRange)?;
        let maximum_input = i32::try_from(configuration.maximum_access_unit_bytes())
            .map_err(|_| AndroidDecoderError::ConfigurationOutOfRange)?;
        // SAFETY: allocation has no pointer inputs and is checked for null.
        let pointer = unsafe { ndk_sys::AMediaFormat_new() };
        let format = Self(NonNull::new(pointer).ok_or(AndroidDecoderError::FormatCreationFailed)?);
        // SAFETY: the format and permanent C strings remain live for the calls.
        unsafe {
            ndk_sys::AMediaFormat_setString(
                format.0.as_ptr(),
                KEY_MIME.as_ptr(),
                mime_for(configuration.codec()).as_ptr(),
            );
            ndk_sys::AMediaFormat_setInt32(format.0.as_ptr(), KEY_WIDTH.as_ptr(), width);
            ndk_sys::AMediaFormat_setInt32(format.0.as_ptr(), KEY_HEIGHT.as_ptr(), height);
            ndk_sys::AMediaFormat_setInt32(
                format.0.as_ptr(),
                KEY_MAX_INPUT_SIZE.as_ptr(),
                maximum_input,
            );
            if low_latency_hints {
                ndk_sys::AMediaFormat_setInt32(format.0.as_ptr(), KEY_LOW_LATENCY.as_ptr(), 1);
                ndk_sys::AMediaFormat_setInt32(format.0.as_ptr(), KEY_QTI_LOW_LATENCY.as_ptr(), 1);
                ndk_sys::AMediaFormat_setInt32(
                    format.0.as_ptr(),
                    KEY_PRIORITY.as_ptr(),
                    REALTIME_PRIORITY,
                );
                ndk_sys::AMediaFormat_setInt32(
                    format.0.as_ptr(),
                    KEY_OPERATING_RATE.as_ptr(),
                    LOW_LATENCY_OPERATING_RATE,
                );
            }
        }
        Ok(format)
    }

    fn output(codec: NonNull<ndk_sys::AMediaCodec>) -> Result<Self, AndroidDecoderError> {
        // SAFETY: a format-change event was returned by this live codec.
        let pointer = unsafe { ndk_sys::AMediaCodec_getOutputFormat(codec.as_ptr()) };
        NonNull::new(pointer)
            .map(Self)
            .ok_or(AndroidDecoderError::OutputFormatUnavailable)
    }

    fn i32(&self, key: &CStr) -> Option<i32> {
        let mut value = 0;
        // SAFETY: the format, key, and writable output are valid.
        unsafe { ndk_sys::AMediaFormat_getInt32(self.0.as_ptr(), key.as_ptr(), &mut value) }
            .then_some(value)
    }

    fn crop(&self) -> Result<Option<[i32; 4]>, AndroidDecoderError> {
        let mut rect = [0; 4];
        // SAFETY: live format/key and four independent writable outputs.
        let present = unsafe {
            ndk_sys::AMediaFormat_getRect(
                self.0.as_ptr(),
                c"crop".as_ptr(),
                &mut rect[0],
                &mut rect[1],
                &mut rect[2],
                &mut rect[3],
            )
        };
        if present {
            return Ok(Some(rect));
        }
        let keys = [c"crop-left", c"crop-top", c"crop-right", c"crop-bottom"];
        let values = keys.map(|key| self.i32(key));
        if values.iter().all(Option::is_none) {
            return Ok(None);
        }
        let [Some(l), Some(t), Some(r), Some(b)] = values else {
            return Err(AndroidDecoderError::InvalidOutputFormat);
        };
        Ok(Some([l, t, r, b]))
    }
}

impl Drop for Format {
    fn drop(&mut self) {
        // SAFETY: this wrapper uniquely owns the format.
        unsafe { ndk_sys::AMediaFormat_delete(self.0.as_ptr()) };
    }
}

pub(crate) struct AndroidVideoDecoder {
    codec: Option<NonNull<ndk_sys::AMediaCodec>>,
    configuration: Option<DecoderConfiguration>,
    generation: u32,
    format_revision: u32,
    inputs: [Option<NativeInput>; INPUT_CAPACITY],
    pending: [Option<PendingMetadata>; PENDING_CAPACITY],
    outputs: [Option<NativeOutput>; OUTPUT_CAPACITY],
    next_presentation_time_us: i64,
    drain_pending: bool,
    drain_complete_pending: bool,
    snapshot: DecoderSnapshot,
    surface_reader: Option<crate::native_image_probe::Reader>,
}

impl AndroidVideoDecoder {
    pub(crate) fn new() -> Self {
        Self {
            surface_reader: None,
            codec: None,
            configuration: None,
            generation: 0,
            format_revision: 0,
            inputs: [None; INPUT_CAPACITY],
            pending: [None; PENDING_CAPACITY],
            outputs: [None; OUTPUT_CAPACITY],
            next_presentation_time_us: 1,
            drain_pending: false,
            drain_complete_pending: false,
            snapshot: DecoderSnapshot {
                input_capacity: INPUT_CAPACITY,
                output_capacity: OUTPUT_CAPACITY,
                ..DecoderSnapshot::default()
            },
        }
    }

    fn codec(&self) -> Result<NonNull<ndk_sys::AMediaCodec>, AndroidDecoderError> {
        self.codec.ok_or(AndroidDecoderError::NotConfigured)
    }

    pub(crate) fn configure_native_output(
        &mut self,
        configuration: DecoderConfiguration,
    ) -> Result<(), String> {
        if self.codec.is_some() {
            return Err(AndroidDecoderError::AlreadyConfigured.to_string());
        }
        let (width, height) = (configuration.coded_width(), configuration.coded_height());
        if !crate::image_layout::supported_native_extent(width, height) {
            return Err(AndroidDecoderError::ConfigurationOutOfRange.to_string());
        }
        self.surface_reader =
            Some(crate::native_image_probe::Reader::new(width, height).map_err(|e| e.to_string())?);
        self.configure(configuration).map_err(|e| e.to_string())
    }

    pub(crate) fn output_timestamp_ns(
        &self,
        lease: OutputLease,
    ) -> Result<i64, AndroidDecoderError> {
        let slot = self.output_slot(lease)?;
        self.outputs[slot]
            .ok_or(AndroidDecoderError::InvalidLease)?
            .presentation_time_us
            .checked_mul(1000)
            .ok_or(AndroidDecoderError::GenerationExhausted)
    }

    pub(crate) fn poll_native_image(
        &self,
    ) -> Result<Option<crate::native_image_probe::PendingNativeImage>, String> {
        let reader = self
            .surface_reader
            .as_ref()
            .ok_or_else(|| "native reader not configured".to_owned())?;
        crate::native_image_probe::try_acquire_next_image(reader).map_err(|e| e.to_string())
    }

    fn advance_generation(&mut self) -> Result<(), AndroidDecoderError> {
        self.generation = self
            .generation
            .checked_add(1)
            .ok_or(AndroidDecoderError::GenerationExhausted)?;
        Ok(())
    }

    fn input_slot(&self, lease: InputLease) -> Result<usize, AndroidDecoderError> {
        let slot = usize::from(lease.slot);
        if lease.generation != self.generation
            || self.inputs.get(slot).and_then(Option::as_ref).is_none()
        {
            return Err(AndroidDecoderError::InvalidLease);
        }
        Ok(slot)
    }

    fn output_slot(&self, lease: OutputLease) -> Result<usize, AndroidDecoderError> {
        let slot = usize::from(lease.slot);
        if lease.generation != self.generation
            || self.outputs.get(slot).and_then(Option::as_ref).is_none()
        {
            return Err(AndroidDecoderError::InvalidLease);
        }
        Ok(slot)
    }

    fn queue_empty_input(&mut self, slot: usize) -> Result<(), AndroidDecoderError> {
        let input = self.inputs[slot].ok_or(AndroidDecoderError::InvalidLease)?;
        let codec = self.codec()?;
        // SAFETY: the native index is leased and a zero-sized buffer returns it.
        let status = unsafe {
            ndk_sys::AMediaCodec_queueInputBuffer(
                codec.as_ptr(),
                input.index,
                0,
                0,
                self.next_presentation_time_us as u64,
                0,
            )
        };
        if status != ndk_sys::media_status_t::AMEDIA_OK {
            return Err(AndroidDecoderError::QueueInputFailed(status.0));
        }
        self.inputs[slot] = None;
        self.snapshot.retained_inputs -= 1;
        Ok(())
    }

    fn clear_retained(&mut self) -> FlushReport {
        let report = FlushReport {
            inputs_released: self.snapshot.retained_inputs,
            outputs_released: self.snapshot.retained_outputs,
        };
        self.inputs.fill(None);
        self.pending.fill(None);
        self.outputs.fill(None);
        self.snapshot.retained_inputs = 0;
        self.snapshot.retained_outputs = 0;
        self.drain_pending = false;
        self.drain_complete_pending = false;
        report
    }
}

impl Default for AndroidVideoDecoder {
    fn default() -> Self {
        Self::new()
    }
}

impl VideoDecoderBackend for AndroidVideoDecoder {
    type Error = AndroidDecoderError;
    type InputLease = InputLease;
    type OutputLease = OutputLease;

    fn configure(&mut self, configuration: DecoderConfiguration) -> Result<(), Self::Error> {
        if self.codec.is_some() {
            return Err(AndroidDecoderError::AlreadyConfigured);
        }
        let next_generation = self
            .generation
            .checked_add(1)
            .ok_or(AndroidDecoderError::GenerationExhausted)?;
        let window = self
            .surface_reader
            .as_ref()
            .map(|reader| reader.window())
            .transpose()
            .map_err(|_| AndroidDecoderError::SurfaceDispositionUnavailable)?
            .map_or(std::ptr::null_mut(), NonNull::as_ptr);
        // Prefer the low-latency format. Vendors that reject one of the
        // optional keys fail `configure`, so fall back to the plain format
        // with a fresh codec instead of losing video entirely.
        let (codec, low_latency) = match create_configured_codec(configuration, true, window) {
            Ok(codec) => (codec, true),
            Err(low_latency_error) => {
                log::warn!(
                    "MediaCodec {:?} low-latency configure failed ({low_latency_error}); \
                     retrying with default decoder buffering",
                    configuration.codec()
                );
                (
                    create_configured_codec(configuration, false, window)?,
                    false,
                )
            }
        };
        log::info!(
            "MediaCodec {:?} decoder configured {}x{} low_latency={low_latency}",
            configuration.codec(),
            configuration.coded_width(),
            configuration.coded_height()
        );
        // SAFETY: successfully configured codec is started exactly once.
        let start_status = unsafe { ndk_sys::AMediaCodec_start(codec.as_ptr()) };
        if start_status != ndk_sys::media_status_t::AMEDIA_OK {
            // SAFETY: cleanup of the uniquely owned codec.
            unsafe { ndk_sys::AMediaCodec_delete(codec.as_ptr()) };
            return Err(AndroidDecoderError::StartFailed(start_status.0));
        }
        self.generation = next_generation;
        self.codec = Some(codec);
        self.configuration = Some(configuration);
        Ok(())
    }

    fn acquire_input(&mut self) -> Result<InputAdmission<Self::InputLease>, Self::Error> {
        let codec = self.codec()?;
        if self.drain_pending
            || self.inputs.iter().all(Option::is_some)
            || self.pending.iter().all(Option::is_some)
        {
            self.snapshot.input_would_block += 1;
            return Ok(InputAdmission::WouldBlock);
        }
        // SAFETY: live synchronous codec; zero timeout is nonblocking.
        let index = unsafe { ndk_sys::AMediaCodec_dequeueInputBuffer(codec.as_ptr(), 0) };
        if index == ndk_sys::AMEDIACODEC_INFO_TRY_AGAIN_LATER as isize {
            self.snapshot.input_would_block += 1;
            return Ok(InputAdmission::WouldBlock);
        }
        if index < 0 {
            return Err(AndroidDecoderError::UnexpectedInputStatus(index));
        }
        let mut capacity = 0;
        // SAFETY: this index was just leased from this codec.
        let pointer = unsafe {
            ndk_sys::AMediaCodec_getInputBuffer(codec.as_ptr(), index as usize, &mut capacity)
        };
        let pointer = NonNull::new(pointer).ok_or(AndroidDecoderError::InputBufferUnavailable)?;
        let slot = self
            .inputs
            .iter()
            .position(Option::is_none)
            .ok_or(AndroidDecoderError::CorrelationCapacityExhausted)?;
        self.inputs[slot] = Some(NativeInput {
            index: index as usize,
            pointer,
            capacity,
        });
        self.snapshot.retained_inputs += 1;
        Ok(InputAdmission::Acquired(InputLease {
            generation: self.generation,
            slot: slot as u8,
        }))
    }

    fn input_buffer(&mut self, lease: Self::InputLease) -> Result<&mut [u8], Self::Error> {
        let slot = self.input_slot(lease)?;
        let input = self.inputs[slot].ok_or(AndroidDecoderError::InvalidLease)?;
        // SAFETY: MediaCodec owns this buffer but grants exclusive caller use
        // until the corresponding native index is queued.
        Ok(unsafe { std::slice::from_raw_parts_mut(input.pointer.as_ptr(), input.capacity) })
    }

    fn submit_input(
        &mut self,
        lease: Self::InputLease,
        bytes_used: usize,
        metadata: AccessUnitMetadata,
    ) -> Result<(), Self::Error> {
        let slot = self.input_slot(lease)?;
        let input = self.inputs[slot].ok_or(AndroidDecoderError::InvalidLease)?;
        let limit = self
            .configuration
            .ok_or(AndroidDecoderError::NotConfigured)?
            .maximum_access_unit_bytes();
        if bytes_used > input.capacity || bytes_used > limit {
            self.queue_empty_input(slot)?;
            return Err(AndroidDecoderError::AccessUnitTooLarge);
        }
        let pending_slot = self
            .pending
            .iter()
            .position(Option::is_none)
            .ok_or(AndroidDecoderError::CorrelationCapacityExhausted)?;
        let pts = self.next_presentation_time_us;
        let next_pts = pts
            .checked_add(1)
            .ok_or(AndroidDecoderError::GenerationExhausted)?;
        let codec = self.codec()?;
        // SAFETY: this exact native input lease is transferred back once.
        let status = unsafe {
            ndk_sys::AMediaCodec_queueInputBuffer(
                codec.as_ptr(),
                input.index,
                0,
                bytes_used,
                pts as u64,
                0,
            )
        };
        if status != ndk_sys::media_status_t::AMEDIA_OK {
            return Err(AndroidDecoderError::QueueInputFailed(status.0));
        }
        self.inputs[slot] = None;
        self.snapshot.retained_inputs -= 1;
        self.pending[pending_slot] = Some(PendingMetadata {
            presentation_time_us: pts,
            metadata,
        });
        self.next_presentation_time_us = next_pts;
        self.snapshot.access_units_submitted += 1;
        Ok(())
    }

    fn cancel_input(&mut self, lease: Self::InputLease) -> Result<(), Self::Error> {
        let slot = self.input_slot(lease)?;
        self.queue_empty_input(slot)
    }

    fn request_drain(&mut self) -> Result<DrainAdmission, Self::Error> {
        let codec = self.codec()?;
        if self.drain_pending || self.inputs.iter().any(Option::is_some) {
            self.snapshot.input_would_block += 1;
            return Ok(DrainAdmission::WouldBlock);
        }
        // SAFETY: live synchronous codec; zero timeout is nonblocking.
        let index = unsafe { ndk_sys::AMediaCodec_dequeueInputBuffer(codec.as_ptr(), 0) };
        if index == ndk_sys::AMEDIACODEC_INFO_TRY_AGAIN_LATER as isize {
            self.snapshot.input_would_block += 1;
            return Ok(DrainAdmission::WouldBlock);
        }
        if index < 0 {
            return Err(AndroidDecoderError::UnexpectedInputStatus(index));
        }
        // SAFETY: queueing EOS transfers the newly leased native index back.
        let status = unsafe {
            ndk_sys::AMediaCodec_queueInputBuffer(
                codec.as_ptr(),
                index as usize,
                0,
                0,
                self.next_presentation_time_us as u64,
                ndk_sys::AMEDIACODEC_BUFFER_FLAG_END_OF_STREAM,
            )
        };
        if status != ndk_sys::media_status_t::AMEDIA_OK {
            return Err(AndroidDecoderError::QueueInputFailed(status.0));
        }
        self.drain_pending = true;
        self.snapshot.drains_requested += 1;
        Ok(DrainAdmission::Submitted)
    }

    fn poll_output(&mut self) -> Result<DecoderEvent<Self::OutputLease>, Self::Error> {
        if self.drain_complete_pending {
            self.drain_complete_pending = false;
            self.drain_pending = false;
            self.snapshot.drains_completed += 1;
            return Ok(DecoderEvent::DrainComplete);
        }
        let output_slot = match self.outputs.iter().position(Option::is_none) {
            Some(slot) => slot,
            None => return Ok(DecoderEvent::TryAgain),
        };
        let codec = self.codec()?;
        let mut info = ndk_sys::AMediaCodecBufferInfo {
            offset: 0,
            size: 0,
            presentationTimeUs: 0,
            flags: 0,
        };
        // SAFETY: live codec, writable info, and zero-timeout polling.
        let index =
            unsafe { ndk_sys::AMediaCodec_dequeueOutputBuffer(codec.as_ptr(), &mut info, 0) };
        if index == ndk_sys::AMEDIACODEC_INFO_TRY_AGAIN_LATER as isize
            || index == ndk_sys::AMEDIACODEC_INFO_OUTPUT_BUFFERS_CHANGED as isize
        {
            return Ok(DecoderEvent::TryAgain);
        }
        if index == ndk_sys::AMEDIACODEC_INFO_OUTPUT_FORMAT_CHANGED as isize {
            let format = Format::output(codec)?;
            let width = format
                .i32(KEY_WIDTH)
                .and_then(|value| u32::try_from(value).ok())
                .filter(|value| *value != 0)
                .ok_or(AndroidDecoderError::InvalidOutputFormat)?;
            let height = format
                .i32(KEY_HEIGHT)
                .and_then(|value| u32::try_from(value).ok())
                .filter(|value| *value != 0)
                .ok_or(AndroidDecoderError::InvalidOutputFormat)?;
            let crop = format.crop()?;
            let visible = crate::image_layout::visible_dimensions(width, height, crop)
                .ok_or(AndroidDecoderError::InvalidOutputFormat)?;
            log::info!(
                "M8 decoder output format: surface={} coded={}x{} crop={:?} visible={}x{} color_standard={:?} color_range={:?} color_transfer={:?}",
                self.surface_reader.is_some(),
                width,
                height,
                crop,
                visible.0,
                visible.1,
                format.i32(c"color-standard"),
                format.i32(c"color-range"),
                format.i32(c"color-transfer")
            );
            let (width, height) = visible;
            self.format_revision = self
                .format_revision
                .checked_add(1)
                .ok_or(AndroidDecoderError::GenerationExhausted)?;
            return Ok(DecoderEvent::FormatChanged {
                revision: self.format_revision,
                width,
                height,
            });
        }
        if index < 0 {
            return Err(AndroidDecoderError::UnexpectedOutputStatus(index));
        }
        if info.size < 0 {
            return Err(AndroidDecoderError::InvalidOutputSize);
        }
        let eos = info.flags & ndk_sys::AMEDIACODEC_BUFFER_FLAG_END_OF_STREAM != 0;
        let correlated = self.pending.iter().any(|pending| {
            pending.is_some_and(|item| item.presentation_time_us == info.presentationTimeUs)
        });
        if info.size == 0 && (self.surface_reader.is_none() || !correlated) {
            // SAFETY: empty output is released exactly once.
            let status = unsafe {
                ndk_sys::AMediaCodec_releaseOutputBuffer(codec.as_ptr(), index as usize, false)
            };
            if status != ndk_sys::media_status_t::AMEDIA_OK {
                return Err(AndroidDecoderError::ReleaseOutputFailed(status.0));
            }
            if eos {
                self.drain_pending = false;
                self.snapshot.drains_completed += 1;
                return Ok(DecoderEvent::DrainComplete);
            }
            return Ok(DecoderEvent::TryAgain);
        }
        let pending_slot = self
            .pending
            .iter()
            .position(|pending| {
                pending.is_some_and(|item| item.presentation_time_us == info.presentationTimeUs)
            })
            .ok_or(AndroidDecoderError::MissingOutputMetadata)?;
        let metadata = self.pending[pending_slot]
            .take()
            .ok_or(AndroidDecoderError::MissingOutputMetadata)?
            .metadata;
        if self.format_revision == 0 {
            return Err(AndroidDecoderError::InvalidOutputFormat);
        }
        self.outputs[output_slot] = Some(NativeOutput {
            index: index as usize,
            presentation_time_us: info.presentationTimeUs,
        });
        self.snapshot.retained_outputs += 1;
        self.snapshot.outputs_completed += 1;
        self.drain_complete_pending |= eos;
        Ok(DecoderEvent::OutputReady(DecodedOutput {
            lease: OutputLease {
                generation: self.generation,
                slot: output_slot as u8,
            },
            metadata,
            format_revision: self.format_revision,
        }))
    }

    fn release_output(
        &mut self,
        lease: Self::OutputLease,
        disposition: OutputDisposition,
    ) -> Result<(), Self::Error> {
        let render = disposition == OutputDisposition::RenderNow;
        if disposition != OutputDisposition::Discard && !(render && self.surface_reader.is_some()) {
            return Err(AndroidDecoderError::SurfaceDispositionUnavailable);
        }
        let slot = self.output_slot(lease)?;
        let output = self.outputs[slot].ok_or(AndroidDecoderError::InvalidLease)?;
        let codec = self.codec()?;
        // SAFETY: this native output lease is returned exactly once.
        let status = unsafe {
            ndk_sys::AMediaCodec_releaseOutputBuffer(codec.as_ptr(), output.index, render)
        };
        if status != ndk_sys::media_status_t::AMEDIA_OK {
            return Err(AndroidDecoderError::ReleaseOutputFailed(status.0));
        }
        self.outputs[slot] = None;
        self.snapshot.retained_outputs -= 1;
        if !render {
            self.snapshot.outputs_discarded += 1;
        }
        Ok(())
    }

    fn flush(&mut self) -> Result<FlushReport, Self::Error> {
        let codec = self.codec()?;
        // SAFETY: flushing the live synchronous codec invalidates all indices.
        let status = unsafe { ndk_sys::AMediaCodec_flush(codec.as_ptr()) };
        if status != ndk_sys::media_status_t::AMEDIA_OK {
            return Err(AndroidDecoderError::FlushFailed(status.0));
        }
        let report = self.clear_retained();
        self.advance_generation()?;
        self.snapshot.flushes += 1;
        Ok(report)
    }

    fn stop(&mut self) -> Result<FlushReport, Self::Error> {
        let Some(codec) = self.codec.take() else {
            return Ok(FlushReport::default());
        };
        let report = self.clear_retained();
        // SAFETY: the uniquely owned started codec is stopped then deleted.
        let stop_status = unsafe { ndk_sys::AMediaCodec_stop(codec.as_ptr()) };
        let delete_status = unsafe { ndk_sys::AMediaCodec_delete(codec.as_ptr()) };
        self.configuration = None;
        self.surface_reader = None;
        self.advance_generation()?;
        if stop_status != ndk_sys::media_status_t::AMEDIA_OK {
            return Err(AndroidDecoderError::StopFailed(stop_status.0));
        }
        if delete_status != ndk_sys::media_status_t::AMEDIA_OK {
            return Err(AndroidDecoderError::DeleteFailed(delete_status.0));
        }
        Ok(report)
    }

    fn snapshot(&self) -> DecoderSnapshot {
        self.snapshot
    }
}

impl Drop for AndroidVideoDecoder {
    fn drop(&mut self) {
        if let Err(error) = self.stop() {
            log::error!("M8 Android decoder drop cleanup failed: {error}");
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct BackendProbeReport {
    pub submitted: usize,
    pub completed: usize,
    pub format_changes: usize,
    pub drain_complete: bool,
    pub final_snapshot: DecoderSnapshot,
    pub eos_flush_report: FlushReport,
    pub retained_flush_report: FlushReport,
    pub stale_input_rejected: bool,
    pub stale_output_rejected: bool,
    pub stop_report: FlushReport,
}

fn probe_metadata(frame: u64) -> AccessUnitMetadata {
    AccessUnitMetadata {
        frame_id: FrameId::new(frame),
        source_time: TimestampNs::new(ClockDomain::Pc, frame),
        target_display_time: TimestampNs::new(ClockDomain::Headset, frame),
        dependency: AccessUnitDependency::Independent,
    }
}

pub(crate) fn probe_backend_contract() -> Result<BackendProbeReport, AndroidDecoderError> {
    let table = access_units().map_err(|_| AndroidDecoderError::FixtureInvalid)?;
    let configuration = DecoderConfiguration::new(VideoCodec::Avc, 320, 180, 64 * 1_024)
        .map_err(|_| AndroidDecoderError::ConfigurationOutOfRange)?;
    let mut decoder = AndroidVideoDecoder::new();
    decoder.configure(configuration)?;
    let deadline = Instant::now() + PROBE_TIMEOUT;
    let mut submitted = 0;
    let mut completed = 0;
    let mut format_changes = 0;
    let mut drain_submitted = false;
    let mut drain_complete = false;

    while Instant::now() < deadline && !drain_complete {
        if submitted < ACCESS_UNIT_COUNT {
            if let InputAdmission::Acquired(lease) = decoder.acquire_input()? {
                let unit = table
                    .bytes(BYTES, submitted)
                    .ok_or(AndroidDecoderError::FixtureInvalid)?;
                decoder.input_buffer(lease)?[..unit.len()].copy_from_slice(unit);
                decoder.submit_input(lease, unit.len(), probe_metadata(submitted as u64))?;
                submitted += 1;
            }
        } else if !drain_submitted && decoder.request_drain()? == DrainAdmission::Submitted {
            drain_submitted = true;
        }

        match decoder.poll_output()? {
            DecoderEvent::TryAgain => {}
            DecoderEvent::FormatChanged { width, height, .. } => {
                if width != 320 || height != 180 {
                    return Err(AndroidDecoderError::InvalidOutputFormat);
                }
                format_changes += 1;
            }
            DecoderEvent::OutputReady(output) => {
                if output.metadata.frame_id != FrameId::new(completed as u64) {
                    return Err(AndroidDecoderError::MissingOutputMetadata);
                }
                decoder.release_output(output.lease, OutputDisposition::Discard)?;
                completed += 1;
            }
            DecoderEvent::DrainComplete => drain_complete = true,
        }
        std::thread::sleep(PROBE_POLL_PAUSE);
    }
    if !drain_complete || completed != ACCESS_UNIT_COUNT {
        return Err(AndroidDecoderError::ProbeTimedOut);
    }
    let final_snapshot = decoder.snapshot();
    let eos_flush_report = decoder.flush()?;

    let unit = table
        .bytes(BYTES, 0)
        .ok_or(AndroidDecoderError::FixtureInvalid)?;
    let retained_output = loop {
        if Instant::now() >= deadline {
            return Err(AndroidDecoderError::ProbeTimedOut);
        }
        if let InputAdmission::Acquired(lease) = decoder.acquire_input()? {
            decoder.input_buffer(lease)?[..unit.len()].copy_from_slice(unit);
            decoder.submit_input(lease, unit.len(), probe_metadata(100))?;
            break loop {
                if Instant::now() >= deadline {
                    return Err(AndroidDecoderError::ProbeTimedOut);
                }
                match decoder.poll_output()? {
                    DecoderEvent::OutputReady(output) => break output.lease,
                    DecoderEvent::TryAgain | DecoderEvent::FormatChanged { .. } => {
                        std::thread::sleep(PROBE_POLL_PAUSE);
                    }
                    DecoderEvent::DrainComplete => {
                        return Err(AndroidDecoderError::MissingOutputMetadata);
                    }
                }
            };
        }
        std::thread::sleep(PROBE_POLL_PAUSE);
    };
    let retained_input = loop {
        if Instant::now() >= deadline {
            return Err(AndroidDecoderError::ProbeTimedOut);
        }
        if let InputAdmission::Acquired(lease) = decoder.acquire_input()? {
            break lease;
        }
        std::thread::sleep(PROBE_POLL_PAUSE);
    };
    let retained_flush_report = decoder.flush()?;
    let stale_input_rejected = matches!(
        decoder.input_buffer(retained_input),
        Err(AndroidDecoderError::InvalidLease)
    );
    let stale_output_rejected = matches!(
        decoder.release_output(retained_output, OutputDisposition::Discard),
        Err(AndroidDecoderError::InvalidLease)
    );
    if !stale_input_rejected || !stale_output_rejected {
        return Err(AndroidDecoderError::InvalidLease);
    }
    let stop_report = decoder.stop()?;
    Ok(BackendProbeReport {
        submitted,
        completed,
        format_changes,
        drain_complete,
        final_snapshot,
        eos_flush_report,
        retained_flush_report,
        stale_input_rejected,
        stale_output_rejected,
        stop_report,
    })
}
