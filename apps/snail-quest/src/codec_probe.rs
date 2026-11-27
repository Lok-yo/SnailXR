//! Android-only MediaCodec creation probe for M8-1.

use std::ffi::{c_char, CStr};
use std::ptr::NonNull;
use std::time::{Duration, Instant};

use crate::avc_fixture::{access_units, ACCESS_UNIT_COUNT, BYTES};

const AVC_MIME: &CStr = c"video/avc";
const KEY_MIME: &CStr = c"mime";
const KEY_WIDTH: &CStr = c"width";
const KEY_HEIGHT: &CStr = c"height";
const KEY_FRAME_RATE: &CStr = c"frame-rate";
const KEY_MAX_INPUT_SIZE: &CStr = c"max-input-size";
const KEY_LOW_LATENCY: &CStr = c"low-latency";
const PROBE_WIDTH: i32 = 320;
const PROBE_HEIGHT: i32 = 180;
const PROBE_FRAME_RATE: i32 = 30;
const PROBE_MAX_INPUT_BYTES: i32 = 64 * 1_024;
const FRAME_INTERVAL_US: u64 = 33_333;
const DECODE_TIMEOUT: Duration = Duration::from_secs(3);
const POLL_PAUSE: Duration = Duration::from_micros(100);
const RETAINED_OUTPUT_LIMIT: usize = 4;
const PRESSURE_SUBMISSION_LIMIT: usize = 64;

/// Finite evidence returned after creating and destroying one decoder.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct CodecProbeReport {
    pub mime: &'static str,
    pub component_name: String,
    /// Name-based observation only; configuration/decode evidence is separate.
    pub hardware_named: bool,
    pub width: i32,
    pub height: i32,
    pub frame_rate: i32,
    pub requested_maximum_input_bytes: i32,
    pub accepted_maximum_input_bytes: Option<i32>,
    pub low_latency_requested: bool,
    pub low_latency_accepted: Option<bool>,
    pub submitted_access_units: usize,
    pub decoded_outputs: usize,
    pub end_of_stream_seen: bool,
    pub output_format_changes: usize,
    pub output_width: Option<i32>,
    pub output_height: Option<i32>,
    pub largest_input_buffer_bytes: usize,
    pub first_output_latency_ns: Option<u64>,
    pub decode_elapsed_ns: u64,
    pub pressure_submissions: usize,
    pub pressure_input_would_block: usize,
    pub flush_invalidated_outputs: usize,
    pub recovery_decoded_outputs: usize,
    pub recovery_end_of_stream_seen: bool,
}

/// Failure from the finite Android decoder creation probe.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum CodecProbeError {
    CreationFailed,
    FormatCreationFailed,
    NameFailed(i32),
    InvalidName,
    ConfigureFailed(i32),
    StartFailed(i32),
    FixtureInvalid,
    UnexpectedInputStatus(isize),
    InputBufferUnavailable,
    InputBufferTooSmall,
    QueueInputFailed(i32),
    UnexpectedOutputStatus(isize),
    InvalidOutputSize,
    UnexpectedOutput,
    PresentationTimestampMismatch,
    ReleaseOutputFailed(i32),
    DecodeTimedOut,
    PressureTimedOut,
    FlushFailed(i32),
    StopFailed(i32),
    DeleteFailed(i32),
}

impl core::fmt::Display for CodecProbeError {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::CreationFailed => formatter.write_str("MediaCodec returned no AVC decoder"),
            Self::FormatCreationFailed => formatter.write_str("AMediaFormat_new returned null"),
            Self::NameFailed(status) => {
                write!(formatter, "AMediaCodec_getName failed with status {status}")
            }
            Self::InvalidName => {
                formatter.write_str("MediaCodec returned an invalid component name")
            }
            Self::ConfigureFailed(status) => {
                write!(
                    formatter,
                    "AMediaCodec_configure failed with status {status}"
                )
            }
            Self::StartFailed(status) => {
                write!(formatter, "AMediaCodec_start failed with status {status}")
            }
            Self::FixtureInvalid => formatter.write_str("embedded AVC fixture framing is invalid"),
            Self::UnexpectedInputStatus(status) => {
                write!(formatter, "unexpected input dequeue status {status}")
            }
            Self::InputBufferUnavailable => {
                formatter.write_str("dequeued MediaCodec input buffer was unavailable")
            }
            Self::InputBufferTooSmall => {
                formatter.write_str("MediaCodec input buffer was smaller than one access unit")
            }
            Self::QueueInputFailed(status) => {
                write!(
                    formatter,
                    "queueing MediaCodec input failed with status {status}"
                )
            }
            Self::UnexpectedOutputStatus(status) => {
                write!(formatter, "unexpected output dequeue status {status}")
            }
            Self::InvalidOutputSize => {
                formatter.write_str("MediaCodec returned a negative output size")
            }
            Self::UnexpectedOutput => {
                formatter.write_str("MediaCodec returned more decoded frames than submitted")
            }
            Self::PresentationTimestampMismatch => {
                formatter.write_str("decoded output presentation timestamp did not correlate")
            }
            Self::ReleaseOutputFailed(status) => {
                write!(
                    formatter,
                    "releasing MediaCodec output failed with status {status}"
                )
            }
            Self::DecodeTimedOut => {
                formatter.write_str("finite MediaCodec decode did not reach EOS before deadline")
            }
            Self::PressureTimedOut => {
                formatter.write_str("MediaCodec did not expose bounded retained outputs in time")
            }
            Self::FlushFailed(status) => {
                write!(formatter, "AMediaCodec_flush failed with status {status}")
            }
            Self::StopFailed(status) => {
                write!(formatter, "AMediaCodec_stop failed with status {status}")
            }
            Self::DeleteFailed(status) => {
                write!(formatter, "AMediaCodec_delete failed with status {status}")
            }
        }
    }
}

struct CodecHandle(NonNull<ndk_sys::AMediaCodec>);

struct FormatHandle(NonNull<ndk_sys::AMediaFormat>);

impl FormatHandle {
    fn from_codec_input(codec: &CodecHandle) -> Result<Self, CodecProbeError> {
        // SAFETY: the codec is configured and live. API 28+ returns a new
        // caller-owned format or null; Quest reports API 34.
        let format = unsafe { ndk_sys::AMediaCodec_getInputFormat(codec.0.as_ptr()) };
        NonNull::new(format)
            .map(Self)
            .ok_or(CodecProbeError::FormatCreationFailed)
    }

    fn from_codec_output(codec: &CodecHandle) -> Result<Self, CodecProbeError> {
        // SAFETY: the codec is started and live. A format-change event makes
        // the returned caller-owned output format available.
        let format = unsafe { ndk_sys::AMediaCodec_getOutputFormat(codec.0.as_ptr()) };
        NonNull::new(format)
            .map(Self)
            .ok_or(CodecProbeError::FormatCreationFailed)
    }

    fn avc_probe() -> Result<Self, CodecProbeError> {
        // SAFETY: allocation has no input pointers and the result is checked.
        let format = unsafe { ndk_sys::AMediaFormat_new() };
        let handle = Self(NonNull::new(format).ok_or(CodecProbeError::FormatCreationFailed)?);
        // SAFETY: the format is live; keys and MIME are permanent C strings.
        unsafe {
            ndk_sys::AMediaFormat_setString(
                handle.0.as_ptr(),
                KEY_MIME.as_ptr(),
                AVC_MIME.as_ptr(),
            );
            ndk_sys::AMediaFormat_setInt32(handle.0.as_ptr(), KEY_WIDTH.as_ptr(), PROBE_WIDTH);
            ndk_sys::AMediaFormat_setInt32(handle.0.as_ptr(), KEY_HEIGHT.as_ptr(), PROBE_HEIGHT);
            ndk_sys::AMediaFormat_setInt32(
                handle.0.as_ptr(),
                KEY_FRAME_RATE.as_ptr(),
                PROBE_FRAME_RATE,
            );
            ndk_sys::AMediaFormat_setInt32(
                handle.0.as_ptr(),
                KEY_MAX_INPUT_SIZE.as_ptr(),
                PROBE_MAX_INPUT_BYTES,
            );
            ndk_sys::AMediaFormat_setInt32(handle.0.as_ptr(), KEY_LOW_LATENCY.as_ptr(), 1);
        }
        Ok(handle)
    }

    fn get_i32(&self, key: &CStr) -> Option<i32> {
        let mut value = 0_i32;
        // SAFETY: the format and permanent key string are live; `value` is a
        // valid writable output. False means the optional key was not retained.
        unsafe { ndk_sys::AMediaFormat_getInt32(self.0.as_ptr(), key.as_ptr(), &mut value) }
            .then_some(value)
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct DecodeStats {
    submitted_access_units: usize,
    decoded_outputs: usize,
    end_of_stream_seen: bool,
    output_format_changes: usize,
    output_width: Option<i32>,
    output_height: Option<i32>,
    largest_input_buffer_bytes: usize,
    first_output_latency_ns: Option<u64>,
    decode_elapsed_ns: u64,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct FlushRecoveryStats {
    pressure_submissions: usize,
    pressure_input_would_block: usize,
    flush_invalidated_outputs: usize,
    recovery: DecodeStats,
}

fn duration_ns(duration: Duration) -> u64 {
    duration.as_nanos().try_into().unwrap_or(u64::MAX)
}

fn decode_fixture(codec: &CodecHandle) -> Result<DecodeStats, CodecProbeError> {
    let units = access_units().map_err(|_| CodecProbeError::FixtureInvalid)?;
    let started = Instant::now();
    let deadline = started + DECODE_TIMEOUT;
    let mut stats = DecodeStats::default();
    let mut first_submit = None;

    while Instant::now() < deadline {
        if stats.submitted_access_units < ACCESS_UNIT_COUNT {
            // SAFETY: the started codec is live. A zero timeout makes this an
            // admission poll rather than an unbounded wait.
            let input_index =
                unsafe { ndk_sys::AMediaCodec_dequeueInputBuffer(codec.0.as_ptr(), 0) };
            if input_index >= 0 {
                let unit = units
                    .bytes(BYTES, stats.submitted_access_units)
                    .ok_or(CodecProbeError::FixtureInvalid)?;
                let mut capacity = 0_usize;
                // SAFETY: the non-negative index was just dequeued from this
                // codec; MediaCodec owns the storage until it is queued.
                let input = unsafe {
                    ndk_sys::AMediaCodec_getInputBuffer(
                        codec.0.as_ptr(),
                        input_index as usize,
                        &mut capacity,
                    )
                };
                let input = NonNull::new(input).ok_or(CodecProbeError::InputBufferUnavailable)?;
                if unit.len() > capacity {
                    return Err(CodecProbeError::InputBufferTooSmall);
                }
                // SAFETY: `input` is valid for `capacity` bytes, and the bound
                // above proves the source fits without overlap.
                unsafe {
                    std::ptr::copy_nonoverlapping(unit.as_ptr(), input.as_ptr(), unit.len());
                }
                stats.largest_input_buffer_bytes = stats.largest_input_buffer_bytes.max(capacity);
                let timestamp_us = stats.submitted_access_units as u64 * FRAME_INTERVAL_US;
                let flags = if stats.submitted_access_units + 1 == ACCESS_UNIT_COUNT {
                    ndk_sys::AMEDIACODEC_BUFFER_FLAG_END_OF_STREAM
                } else {
                    0
                };
                // SAFETY: the input index remains owned by the caller until
                // this exact queue operation transfers it back to MediaCodec.
                let status = unsafe {
                    ndk_sys::AMediaCodec_queueInputBuffer(
                        codec.0.as_ptr(),
                        input_index as usize,
                        0,
                        unit.len(),
                        timestamp_us,
                        flags,
                    )
                };
                if status != ndk_sys::media_status_t::AMEDIA_OK {
                    return Err(CodecProbeError::QueueInputFailed(status.0));
                }
                first_submit.get_or_insert_with(Instant::now);
                stats.submitted_access_units += 1;
            } else if input_index != ndk_sys::AMEDIACODEC_INFO_TRY_AGAIN_LATER as isize {
                return Err(CodecProbeError::UnexpectedInputStatus(input_index));
            }
        }

        let mut info = ndk_sys::AMediaCodecBufferInfo {
            offset: 0,
            size: 0,
            presentationTimeUs: 0,
            flags: 0,
        };
        // SAFETY: the started codec is live and `info` is writable. A zero
        // timeout preserves nonblocking output observation.
        let output_index =
            unsafe { ndk_sys::AMediaCodec_dequeueOutputBuffer(codec.0.as_ptr(), &mut info, 0) };
        if output_index >= 0 {
            let validation = if info.size < 0 {
                Err(CodecProbeError::InvalidOutputSize)
            } else if info.size > 0 {
                if stats.decoded_outputs >= ACCESS_UNIT_COUNT {
                    Err(CodecProbeError::UnexpectedOutput)
                } else {
                    let expected_us = stats.decoded_outputs as i64 * FRAME_INTERVAL_US as i64;
                    if info.presentationTimeUs != expected_us {
                        Err(CodecProbeError::PresentationTimestampMismatch)
                    } else {
                        stats.decoded_outputs += 1;
                        if stats.first_output_latency_ns.is_none() {
                            stats.first_output_latency_ns =
                                first_submit.map(|instant| duration_ns(instant.elapsed()));
                        }
                        Ok(())
                    }
                }
            } else {
                Ok(())
            };
            stats.end_of_stream_seen |=
                info.flags & ndk_sys::AMEDIACODEC_BUFFER_FLAG_END_OF_STREAM != 0;
            // SAFETY: the non-negative output index was dequeued from this
            // codec and is released exactly once without rendering.
            let release_status = unsafe {
                ndk_sys::AMediaCodec_releaseOutputBuffer(
                    codec.0.as_ptr(),
                    output_index as usize,
                    false,
                )
            };
            if release_status != ndk_sys::media_status_t::AMEDIA_OK {
                return Err(CodecProbeError::ReleaseOutputFailed(release_status.0));
            }
            validation?;
        } else if output_index == ndk_sys::AMEDIACODEC_INFO_OUTPUT_FORMAT_CHANGED as isize {
            let output_format = FormatHandle::from_codec_output(codec)?;
            stats.output_width = output_format.get_i32(KEY_WIDTH);
            stats.output_height = output_format.get_i32(KEY_HEIGHT);
            stats.output_format_changes += 1;
        } else if output_index != ndk_sys::AMEDIACODEC_INFO_TRY_AGAIN_LATER as isize
            && output_index != ndk_sys::AMEDIACODEC_INFO_OUTPUT_BUFFERS_CHANGED as isize
        {
            return Err(CodecProbeError::UnexpectedOutputStatus(output_index));
        }

        if stats.end_of_stream_seen && stats.decoded_outputs == ACCESS_UNIT_COUNT {
            stats.decode_elapsed_ns = duration_ns(started.elapsed());
            return Ok(stats);
        }
        std::thread::sleep(POLL_PAUSE);
    }
    Err(CodecProbeError::DecodeTimedOut)
}

fn retain_outputs_then_flush(codec: &CodecHandle) -> Result<FlushRecoveryStats, CodecProbeError> {
    let units = access_units().map_err(|_| CodecProbeError::FixtureInvalid)?;
    let deadline = Instant::now() + DECODE_TIMEOUT;
    let mut stats = FlushRecoveryStats::default();
    let mut retained = [usize::MAX; RETAINED_OUTPUT_LIMIT];

    while Instant::now() < deadline && stats.flush_invalidated_outputs < retained.len() {
        if stats.pressure_submissions < PRESSURE_SUBMISSION_LIMIT {
            // SAFETY: zero-timeout polling on the live synchronous codec does
            // not transfer ownership unless a non-negative index is returned.
            let input_index =
                unsafe { ndk_sys::AMediaCodec_dequeueInputBuffer(codec.0.as_ptr(), 0) };
            if input_index >= 0 {
                let fixture_index = stats.pressure_submissions % ACCESS_UNIT_COUNT;
                let unit = units
                    .bytes(BYTES, fixture_index)
                    .ok_or(CodecProbeError::FixtureInvalid)?;
                let mut capacity = 0_usize;
                // SAFETY: this index is currently leased from this codec.
                let input = unsafe {
                    ndk_sys::AMediaCodec_getInputBuffer(
                        codec.0.as_ptr(),
                        input_index as usize,
                        &mut capacity,
                    )
                };
                let input = NonNull::new(input).ok_or(CodecProbeError::InputBufferUnavailable)?;
                if unit.len() > capacity {
                    return Err(CodecProbeError::InputBufferTooSmall);
                }
                // SAFETY: the access unit fits the codec-owned buffer and the
                // source and destination do not overlap.
                unsafe {
                    std::ptr::copy_nonoverlapping(unit.as_ptr(), input.as_ptr(), unit.len());
                }
                let timestamp_us =
                    1_000_000 + stats.pressure_submissions as u64 * FRAME_INTERVAL_US;
                // SAFETY: queueing transfers this exact leased index back.
                let status = unsafe {
                    ndk_sys::AMediaCodec_queueInputBuffer(
                        codec.0.as_ptr(),
                        input_index as usize,
                        0,
                        unit.len(),
                        timestamp_us,
                        0,
                    )
                };
                if status != ndk_sys::media_status_t::AMEDIA_OK {
                    return Err(CodecProbeError::QueueInputFailed(status.0));
                }
                stats.pressure_submissions += 1;
            } else if input_index == ndk_sys::AMEDIACODEC_INFO_TRY_AGAIN_LATER as isize {
                stats.pressure_input_would_block += 1;
            } else {
                return Err(CodecProbeError::UnexpectedInputStatus(input_index));
            }
        }

        let mut info = ndk_sys::AMediaCodecBufferInfo {
            offset: 0,
            size: 0,
            presentationTimeUs: 0,
            flags: 0,
        };
        // SAFETY: the codec and writable info are live; this is nonblocking.
        let output_index =
            unsafe { ndk_sys::AMediaCodec_dequeueOutputBuffer(codec.0.as_ptr(), &mut info, 0) };
        if output_index >= 0 {
            if info.size < 0 {
                return Err(CodecProbeError::InvalidOutputSize);
            }
            if info.size > 0 {
                retained[stats.flush_invalidated_outputs] = output_index as usize;
                stats.flush_invalidated_outputs += 1;
            } else {
                // SAFETY: empty output is not part of the retained pressure
                // set and is returned exactly once.
                let status = unsafe {
                    ndk_sys::AMediaCodec_releaseOutputBuffer(
                        codec.0.as_ptr(),
                        output_index as usize,
                        false,
                    )
                };
                if status != ndk_sys::media_status_t::AMEDIA_OK {
                    return Err(CodecProbeError::ReleaseOutputFailed(status.0));
                }
            }
        } else if output_index == ndk_sys::AMEDIACODEC_INFO_OUTPUT_FORMAT_CHANGED as isize {
            drop(FormatHandle::from_codec_output(codec)?);
        } else if output_index != ndk_sys::AMEDIACODEC_INFO_TRY_AGAIN_LATER as isize
            && output_index != ndk_sys::AMEDIACODEC_INFO_OUTPUT_BUFFERS_CHANGED as isize
        {
            return Err(CodecProbeError::UnexpectedOutputStatus(output_index));
        }
        std::thread::sleep(POLL_PAUSE);
    }

    if stats.flush_invalidated_outputs != retained.len() {
        return Err(CodecProbeError::PressureTimedOut);
    }
    codec.flush()?;
    // A successful NDK flush invalidates all retained indices, so they must
    // not be individually released afterward.
    debug_assert!(retained.iter().all(|index| *index != usize::MAX));
    stats.recovery = decode_fixture(codec)?;
    Ok(stats)
}

impl Drop for FormatHandle {
    fn drop(&mut self) {
        // SAFETY: the live format is released once by its owning wrapper.
        let status = unsafe { ndk_sys::AMediaFormat_delete(self.0.as_ptr()) };
        if status != ndk_sys::media_status_t::AMEDIA_OK {
            log::error!("M8 format delete failed with status {}", status.0);
        }
    }
}

impl CodecHandle {
    fn create_decoder(mime: &CStr) -> Result<Self, CodecProbeError> {
        // SAFETY: `mime` is a permanently NUL-terminated C string. The returned
        // pointer is checked before being wrapped and remains thread-local.
        let codec = unsafe { ndk_sys::AMediaCodec_createDecoderByType(mime.as_ptr()) };
        NonNull::new(codec)
            .map(Self)
            .ok_or(CodecProbeError::CreationFailed)
    }

    fn name(&self) -> Result<String, CodecProbeError> {
        let mut name: *mut c_char = std::ptr::null_mut();
        // SAFETY: the codec handle is live and `name` points to writable output
        // storage. Android API 34 supports this API (introduced in API 28).
        let status = unsafe { ndk_sys::AMediaCodec_getName(self.0.as_ptr(), &mut name) };
        if status != ndk_sys::media_status_t::AMEDIA_OK {
            return Err(CodecProbeError::NameFailed(status.0));
        }
        let name = NonNull::new(name).ok_or(CodecProbeError::InvalidName)?;
        // SAFETY: successful `AMediaCodec_getName` returns a NUL-terminated
        // string owned by the codec until it is released below.
        let decoded = unsafe { CStr::from_ptr(name.as_ptr()) }
            .to_string_lossy()
            .into_owned();
        // SAFETY: `name` came from this codec and is released exactly once.
        unsafe { ndk_sys::AMediaCodec_releaseName(self.0.as_ptr(), name.as_ptr()) };
        Ok(decoded)
    }

    fn configure(&self, format: &FormatHandle) -> Result<(), CodecProbeError> {
        // SAFETY: both handles are live. Null surface selects byte-buffer
        // output; null crypto selects a clear, non-secure finite probe.
        let status = unsafe {
            ndk_sys::AMediaCodec_configure(
                self.0.as_ptr(),
                format.0.as_ptr(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                0,
            )
        };
        if status == ndk_sys::media_status_t::AMEDIA_OK {
            Ok(())
        } else {
            Err(CodecProbeError::ConfigureFailed(status.0))
        }
    }

    fn start(&self) -> Result<(), CodecProbeError> {
        // SAFETY: the codec was successfully configured and is not started.
        let status = unsafe { ndk_sys::AMediaCodec_start(self.0.as_ptr()) };
        if status == ndk_sys::media_status_t::AMEDIA_OK {
            Ok(())
        } else {
            Err(CodecProbeError::StartFailed(status.0))
        }
    }

    fn stop(&self) -> Result<(), CodecProbeError> {
        // SAFETY: the codec was successfully started and is stopped once.
        let status = unsafe { ndk_sys::AMediaCodec_stop(self.0.as_ptr()) };
        if status == ndk_sys::media_status_t::AMEDIA_OK {
            Ok(())
        } else {
            Err(CodecProbeError::StopFailed(status.0))
        }
    }

    fn flush(&self) -> Result<(), CodecProbeError> {
        // SAFETY: the codec is started. NDK synchronous-mode flush invalidates
        // all outstanding input/output indices and resumes buffer polling.
        let status = unsafe { ndk_sys::AMediaCodec_flush(self.0.as_ptr()) };
        if status == ndk_sys::media_status_t::AMEDIA_OK {
            Ok(())
        } else {
            Err(CodecProbeError::FlushFailed(status.0))
        }
    }

    fn delete(self) -> Result<(), CodecProbeError> {
        // SAFETY: ownership of the live codec handle is consumed exactly once.
        let status = unsafe { ndk_sys::AMediaCodec_delete(self.0.as_ptr()) };
        std::mem::forget(self);
        if status == ndk_sys::media_status_t::AMEDIA_OK {
            Ok(())
        } else {
            Err(CodecProbeError::DeleteFailed(status.0))
        }
    }
}

impl Drop for CodecHandle {
    fn drop(&mut self) {
        // SAFETY: this fallback runs only while the handle is still owned.
        let status = unsafe { ndk_sys::AMediaCodec_delete(self.0.as_ptr()) };
        if status != ndk_sys::media_status_t::AMEDIA_OK {
            log::error!("M8 fallback decoder delete failed with status {}", status.0);
        }
    }
}

pub(crate) fn probe_avc_decoder() -> Result<CodecProbeReport, CodecProbeError> {
    let codec = CodecHandle::create_decoder(AVC_MIME)?;
    let component_name = codec.name()?;
    let hardware_named = component_name.starts_with("c2.qti.")
        || component_name.starts_with("OMX.qcom.")
        || (!component_name.starts_with("c2.android.")
            && !component_name.starts_with("OMX.google."));
    let format = FormatHandle::avc_probe()?;
    codec.configure(&format)?;
    let accepted_format = FormatHandle::from_codec_input(&codec)?;
    let accepted_maximum_input_bytes = accepted_format.get_i32(KEY_MAX_INPUT_SIZE);
    let low_latency_accepted = accepted_format
        .get_i32(KEY_LOW_LATENCY)
        .map(|value| value != 0);
    codec.start()?;
    let decode_result = decode_fixture(&codec);
    let flush_recovery_result = decode_result.and_then(|decode| {
        codec.flush()?;
        retain_outputs_then_flush(&codec).map(|flush_recovery| (decode, flush_recovery))
    });
    let stop_result = codec.stop();
    let delete_result = codec.delete();
    let (decode, flush_recovery) = flush_recovery_result?;
    stop_result?;
    delete_result?;
    Ok(CodecProbeReport {
        mime: "video/avc",
        component_name,
        hardware_named,
        width: PROBE_WIDTH,
        height: PROBE_HEIGHT,
        frame_rate: PROBE_FRAME_RATE,
        requested_maximum_input_bytes: PROBE_MAX_INPUT_BYTES,
        accepted_maximum_input_bytes,
        low_latency_requested: true,
        low_latency_accepted,
        submitted_access_units: decode.submitted_access_units,
        decoded_outputs: decode.decoded_outputs,
        end_of_stream_seen: decode.end_of_stream_seen,
        output_format_changes: decode.output_format_changes,
        output_width: decode.output_width,
        output_height: decode.output_height,
        largest_input_buffer_bytes: decode.largest_input_buffer_bytes,
        first_output_latency_ns: decode.first_output_latency_ns,
        decode_elapsed_ns: decode.decode_elapsed_ns,
        pressure_submissions: flush_recovery.pressure_submissions,
        pressure_input_would_block: flush_recovery.pressure_input_would_block,
        flush_invalidated_outputs: flush_recovery.flush_invalidated_outputs,
        recovery_decoded_outputs: flush_recovery.recovery.decoded_outputs,
        recovery_end_of_stream_seen: flush_recovery.recovery.end_of_stream_seen,
    })
}
