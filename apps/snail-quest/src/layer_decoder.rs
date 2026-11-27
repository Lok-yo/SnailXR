//! Decoder thread of the native desktop layer (`snailxr-layer-dec`).
//!
//! One `AMediaCodec` configured with the layer surface's `ANativeWindow`:
//! every decoded frame is released with `render = true`, so it goes straight
//! into the compositor's buffer queue. No image reader, no Vulkan import,
//! no copy. The codec is recreated whenever the stream or the surface
//! changes, and asks the PC for a keyframe each time it starts.

use std::ffi::CStr;
use std::ptr::NonNull;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use snail_codec::VideoCodec;

use crate::desktop_layer::{DecoderTarget, DesktopLayerLink, LayerFrame, NextFrame};

const KEY_MIME: &CStr = c"mime";
const KEY_WIDTH: &CStr = c"width";
const KEY_HEIGHT: &CStr = c"height";
const KEY_MAX_INPUT_SIZE: &CStr = c"max-input-size";
const KEY_LOW_LATENCY: &CStr = c"low-latency";
const KEY_QTI_LOW_LATENCY: &CStr = c"vendor.qti-ext-dec-low-latency.enable";
/// Largest encoded layer frame accepted.
const MAX_INPUT_BYTES: i32 = 2 * 1024 * 1024;
/// How long a frame may wait for a free codec input buffer.
const INPUT_TIMEOUT_US: i64 = 8_000;
/// Poll interval for decoded output while frames are in flight or recently arrived.
const ACTIVE_IDLE_WAIT: Duration = Duration::from_millis(4);
/// Poll interval when the desktop is static and no frames are in flight.
const QUIET_IDLE_WAIT: Duration = Duration::from_millis(200);
/// Keep active polling for this long after the last queued input frame.
const ACTIVE_TAIL: Duration = Duration::from_millis(250);
/// Minimum interval between decoder-side keyframe retries while awaiting an IDR.
const KEYFRAME_RETRY_INTERVAL: Duration = Duration::from_millis(500);
/// Pause after a codec failure before trying again.
const ERROR_BACKOFF: Duration = Duration::from_millis(250);

/// The running decoder thread.
pub(crate) struct LayerDecoderThread {
    link: DesktopLayerLink,
    thread: Option<JoinHandle<()>>,
}

impl LayerDecoderThread {
    pub(crate) fn spawn(link: DesktopLayerLink) -> std::io::Result<Self> {
        let worker = link.clone();
        let thread = std::thread::Builder::new()
            .name("snailxr-layer-dec".into())
            .spawn(move || run(&worker))?;
        Ok(Self {
            link,
            thread: Some(thread),
        })
    }

    pub(crate) fn shutdown(mut self) {
        self.stop_and_join();
    }

    fn stop_and_join(&mut self) {
        self.link.stop();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for LayerDecoderThread {
    fn drop(&mut self) {
        self.stop_and_join();
    }
}

/// RAII guard marking the window generation as actively bound to a `Codec` so
/// the XR thread can wait for `AMediaCodec_stop` + `delete` before calling
/// `xrDestroySwapchain`.
struct ActiveDecoderGuard<'a>(&'a DesktopLayerLink);

impl<'a> ActiveDecoderGuard<'a> {
    fn new(link: &'a DesktopLayerLink, window_generation: u64) -> Self {
        link.mark_decoder_active(Some(window_generation));
        Self(link)
    }
}

impl Drop for ActiveDecoderGuard<'_> {
    fn drop(&mut self) {
        self.0.mark_decoder_active(None);
    }
}

fn run(link: &DesktopLayerLink) {
    log::info!("SnailXR desktop layer decoder thread started");
    while !link.is_stopping() {
        let Some(target) = link.wait_for_target(Duration::from_millis(200)) else {
            continue;
        };
        let failed = {
            let _guard = ActiveDecoderGuard::new(link, target.window_generation);
            match Codec::open(&target) {
                Ok(codec) => {
                    link.count(|report| report.decoder_restarts += 1);
                    log::info!(
                        "SnailXR desktop layer decoder ready: stream={} rev={} {:?} {}x{}",
                        target.stream.stream_id,
                        target.stream.config_revision,
                        target.stream.codec,
                        target.stream.width,
                        target.stream.height
                    );
                    link.prepare_for_decoder_start();
                    decode(link, &target, codec)
                }
                Err(error) => {
                    link.count(|report| report.decoder_errors += 1);
                    log::error!("SnailXR desktop layer decoder unavailable: {error}");
                    true
                }
            }
        };
        if failed {
            link.wait_backoff(ERROR_BACKOFF);
        }
    }
    log::info!(
        "SnailXR desktop layer decoder thread stopped: {:?}",
        link.report()
    );
}

/// Feeds `codec` until the target changes or the link stops. Returns `true` on
/// codec error so the caller can back off after releasing `ActiveDecoderGuard`.
fn decode(link: &DesktopLayerLink, target: &DecoderTarget, mut codec: Codec) -> bool {
    let revision = target.stream.config_revision;
    let mut awaiting_keyframe = true;
    let mut in_flight = 0_u64;
    let mut last_input_at = Instant::now();
    let mut last_kf_req_at = Instant::now();
    let mut last_log = Instant::now();
    loop {
        let wait = if in_flight > 0 || last_input_at.elapsed() < ACTIVE_TAIL {
            ACTIVE_IDLE_WAIT
        } else {
            QUIET_IDLE_WAIT
        };
        match link.next_frame(revision, target.window_generation, wait) {
            NextFrame::Stop | NextFrame::Retarget => return false,
            NextFrame::Idle => {
                if awaiting_keyframe && last_kf_req_at.elapsed() >= KEYFRAME_RETRY_INTERVAL {
                    link.want_keyframe();
                    last_kf_req_at = Instant::now();
                }
            }
            NextFrame::Frame(frame) => {
                if awaiting_keyframe && !frame.keyframe {
                    link.count(|report| report.frames_dropped += 1);
                    if last_kf_req_at.elapsed() >= KEYFRAME_RETRY_INTERVAL {
                        link.want_keyframe();
                        last_kf_req_at = Instant::now();
                    }
                } else {
                    match codec.queue(&frame) {
                        Ok(true) => {
                            awaiting_keyframe = false;
                            in_flight = in_flight.saturating_add(1);
                            last_input_at = Instant::now();
                        }
                        Ok(false) => {
                            // No input buffer in time: flush stale state and request an IDR.
                            link.count(|report| report.frames_dropped += 1);
                            awaiting_keyframe = true;
                            in_flight = 0;
                            if let Err(error) = codec.flush() {
                                link.count(|report| report.decoder_errors += 1);
                                log::error!("SnailXR desktop layer flush failed: {error}");
                                return true;
                            }
                            link.want_keyframe();
                            last_kf_req_at = Instant::now();
                        }
                        Err(error) => {
                            link.count(|report| report.decoder_errors += 1);
                            log::error!("SnailXR desktop layer decode failed: {error}");
                            return true;
                        }
                    }
                }
            }
        }
        match codec.render_ready() {
            Ok(rendered) => {
                if rendered > 0 {
                    in_flight = in_flight.saturating_sub(rendered);
                    link.rendered_batch(revision, rendered);
                }
            }
            Err(error) => {
                link.count(|report| report.decoder_errors += 1);
                log::error!("SnailXR desktop layer output failed: {error}");
                return true;
            }
        }
        if last_log.elapsed() >= Duration::from_secs(10) {
            last_log = Instant::now();
            log::info!("SnailXR desktop layer: {:?}", link.report());
        }
    }
}

/// One configured and started `AMediaCodec` rendering into a window.
struct Codec {
    codec: NonNull<ndk_sys::AMediaCodec>,
    started: bool,
    next_pts_us: u64,
}

impl Codec {
    fn open(target: &DecoderTarget) -> Result<Self, String> {
        let mime: &CStr = match target.stream.codec {
            VideoCodec::Avc => c"video/avc",
            VideoCodec::Hevc => c"video/hevc",
        };
        let width = i32::try_from(target.stream.width).map_err(|e| e.to_string())?;
        let height = i32::try_from(target.stream.height).map_err(|e| e.to_string())?;
        // SAFETY: allocation without inputs, checked for null.
        let format = NonNull::new(unsafe { ndk_sys::AMediaFormat_new() })
            .ok_or("AMediaFormat_new failed")?;
        // SAFETY: live format and permanent C strings.
        unsafe {
            let f = format.as_ptr();
            ndk_sys::AMediaFormat_setString(f, KEY_MIME.as_ptr(), mime.as_ptr());
            ndk_sys::AMediaFormat_setInt32(f, KEY_WIDTH.as_ptr(), width);
            ndk_sys::AMediaFormat_setInt32(f, KEY_HEIGHT.as_ptr(), height);
            ndk_sys::AMediaFormat_setInt32(f, KEY_MAX_INPUT_SIZE.as_ptr(), MAX_INPUT_BYTES);
            ndk_sys::AMediaFormat_setInt32(f, KEY_LOW_LATENCY.as_ptr(), 1);
            ndk_sys::AMediaFormat_setInt32(f, KEY_QTI_LOW_LATENCY.as_ptr(), 1);
        }
        // SAFETY: permanent MIME string; checked for null.
        let codec =
            NonNull::new(unsafe { ndk_sys::AMediaCodec_createDecoderByType(mime.as_ptr()) });
        let Some(codec) = codec else {
            // SAFETY: the format is owned here.
            unsafe { ndk_sys::AMediaFormat_delete(format.as_ptr()) };
            return Err("AMediaCodec_createDecoderByType failed".into());
        };
        let mut owned = Self {
            codec,
            started: false,
            next_pts_us: 1,
        };
        // SAFETY: live codec and format; the window stays alive while the
        // target (and its NativeWindow reference) is held by the caller,
        // and MediaCodec takes its own reference on configure.
        let status = unsafe {
            ndk_sys::AMediaCodec_configure(
                codec.as_ptr(),
                format.as_ptr(),
                target.window.as_ptr().cast(),
                std::ptr::null_mut(),
                0,
            )
        };
        // SAFETY: the codec copied what it needs from the format.
        unsafe { ndk_sys::AMediaFormat_delete(format.as_ptr()) };
        if status != ndk_sys::media_status_t::AMEDIA_OK {
            return Err(format!("AMediaCodec_configure failed: {}", status.0));
        }
        // SAFETY: configured codec.
        let status = unsafe { ndk_sys::AMediaCodec_start(codec.as_ptr()) };
        if status != ndk_sys::media_status_t::AMEDIA_OK {
            return Err(format!("AMediaCodec_start failed: {}", status.0));
        }
        owned.started = true;
        Ok(owned)
    }

    fn flush(&mut self) -> Result<(), String> {
        // SAFETY: live started codec.
        let status = unsafe { ndk_sys::AMediaCodec_flush(self.codec.as_ptr()) };
        if status != ndk_sys::media_status_t::AMEDIA_OK {
            return Err(format!("AMediaCodec_flush failed: {}", status.0));
        }
        Ok(())
    }

    /// Copies `frame` into an input buffer. `Ok(false)` when none freed up
    /// in time.
    fn queue(&mut self, frame: &LayerFrame) -> Result<bool, String> {
        // SAFETY: live started codec.
        let index = unsafe {
            ndk_sys::AMediaCodec_dequeueInputBuffer(self.codec.as_ptr(), INPUT_TIMEOUT_US)
        };
        if index == ndk_sys::AMEDIACODEC_INFO_TRY_AGAIN_LATER as isize {
            return Ok(false);
        }
        let index = usize::try_from(index).map_err(|_| format!("input status {index}"))?;
        let mut capacity = 0_usize;
        // SAFETY: `index` was just dequeued from this codec.
        let buffer = unsafe {
            ndk_sys::AMediaCodec_getInputBuffer(self.codec.as_ptr(), index, &mut capacity)
        };
        if buffer.is_null() || capacity < frame.bytes.len() {
            // SAFETY: returns the dequeued buffer empty.
            unsafe {
                ndk_sys::AMediaCodec_queueInputBuffer(self.codec.as_ptr(), index, 0, 0, 0, 0);
            }
            return Err(format!(
                "input buffer of {capacity} bytes for a {}-byte frame",
                frame.bytes.len()
            ));
        }
        // SAFETY: `buffer` holds `capacity >= len` writable bytes.
        unsafe {
            std::ptr::copy_nonoverlapping(frame.bytes.as_ptr(), buffer, frame.bytes.len());
        }
        let pts = self.next_pts_us;
        self.next_pts_us = self.next_pts_us.saturating_add(1_000);
        // SAFETY: queues the filled buffer back to its codec.
        let status = unsafe {
            ndk_sys::AMediaCodec_queueInputBuffer(
                self.codec.as_ptr(),
                index,
                0,
                frame.bytes.len(),
                pts,
                0,
            )
        };
        if status != ndk_sys::media_status_t::AMEDIA_OK {
            return Err(format!("AMediaCodec_queueInputBuffer failed: {}", status.0));
        }
        Ok(true)
    }

    /// Renders every decoded frame to the surface; returns how many.
    fn render_ready(&mut self) -> Result<u64, String> {
        let mut rendered = 0;
        loop {
            let mut info = ndk_sys::AMediaCodecBufferInfo {
                offset: 0,
                size: 0,
                presentationTimeUs: 0,
                flags: 0,
            };
            // SAFETY: live codec, writable info, zero timeout.
            let index = unsafe {
                ndk_sys::AMediaCodec_dequeueOutputBuffer(self.codec.as_ptr(), &mut info, 0)
            };
            if index == ndk_sys::AMEDIACODEC_INFO_TRY_AGAIN_LATER as isize {
                return Ok(rendered);
            }
            if index == ndk_sys::AMEDIACODEC_INFO_OUTPUT_FORMAT_CHANGED as isize
                || index == ndk_sys::AMEDIACODEC_INFO_OUTPUT_BUFFERS_CHANGED as isize
            {
                continue;
            }
            let index = usize::try_from(index).map_err(|_| format!("output status {index}"))?;
            // SAFETY: `index` was just dequeued; render it to the surface.
            let status = unsafe {
                ndk_sys::AMediaCodec_releaseOutputBuffer(self.codec.as_ptr(), index, true)
            };
            if status != ndk_sys::media_status_t::AMEDIA_OK {
                return Err(format!(
                    "AMediaCodec_releaseOutputBuffer failed: {}",
                    status.0
                ));
            }
            rendered += 1;
        }
    }
}

impl Drop for Codec {
    fn drop(&mut self) {
        // SAFETY: this wrapper owns the codec; stop only if AMediaCodec_start
        // succeeded, then delete.
        unsafe {
            if self.started {
                ndk_sys::AMediaCodec_stop(self.codec.as_ptr());
            }
            ndk_sys::AMediaCodec_delete(self.codec.as_ptr());
        }
    }
}
