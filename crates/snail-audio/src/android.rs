//! Quest headset audio playback (`AUDIO_V1`) and microphone capture (`MIC_V1`)
//! runtime backed by Android NDK `libaaudio.so` on Android and a deterministic
//! bounded jitter/queue runtime on host targets for testing (ADR-0012, RFC-0008 §6).

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex};

use snail_protocol::{
    AudioPacket, AUDIO_VOLUME_DEFAULT_PERCENT, MAX_AUDIO_FRAME_SAMPLES, MIC_GAIN_DEFAULT_PERCENT,
};

use crate::dsp::{DOWNLINK_CHANNELS, UPLINK_MIC_FRAME_BYTES};
use crate::jitter::{AudioBufferStats, AudioJitterBuffer, DEFAULT_TARGET_PREFILL_FRAMES};

const MAX_UPLINK_MIC_QUEUE_FRAMES: usize = 16;

struct QuestSharedState {
    audio_enabled: AtomicBool,
    audio_volume_percent: AtomicU32,
    mic_enabled: AtomicBool,
    mic_gain_percent: AtomicU32,
    stop: AtomicBool,
    stop_lock: Mutex<bool>,
    stop_cv: Condvar,
    downlink_jitter: Mutex<AudioJitterBuffer>,
    uplink_mic_queue: Mutex<VecDeque<[u8; UPLINK_MIC_FRAME_BYTES]>>,
}

/// Quest headset bidirectional audio runtime.
///
/// On Android (`target_os = "android"`), spawns two low-latency NDK `AAudio`
/// worker threads:
/// 1. Stereo 48 kHz game audio playback (`AAUDIO_USAGE_GAME`, `AAUDIO_PERFORMANCE_MODE_LOW_LATENCY`)
///    fed by an [`AudioJitterBuffer`].
/// 2. Mono 48 kHz voice-communication microphone capture (`AAUDIO_INPUT_PRESET_VOICE_COMMUNICATION`,
///    enabling hardware AEC and noise suppression on Quest 3S) pushing 5 ms (`480 B`) frames
///    into a bounded queue for UDP transmission to `snail-server`.
pub struct QuestAudioRuntime {
    shared: Arc<QuestSharedState>,
    #[cfg(target_os = "android")]
    output_thread: Option<std::thread::JoinHandle<()>>,
    #[cfg(target_os = "android")]
    input_thread: Option<std::thread::JoinHandle<()>>,
}

impl QuestAudioRuntime {
    /// Starts the Quest audio playback and microphone capture runtime for both directions.
    pub fn start() -> Self {
        Self::start_with(true, true)
    }

    /// Starts only the negotiated audio directions (`enable_output` for `AUDIO_V1`,
    /// `enable_input` for `MIC_V1`) so non-audio sessions never open AAudio streams.
    pub fn start_with(enable_output: bool, enable_input: bool) -> Self {
        let shared = Arc::new(QuestSharedState {
            audio_enabled: AtomicBool::new(enable_output),
            audio_volume_percent: AtomicU32::new(AUDIO_VOLUME_DEFAULT_PERCENT),
            mic_enabled: AtomicBool::new(enable_input),
            mic_gain_percent: AtomicU32::new(MIC_GAIN_DEFAULT_PERCENT),
            stop: AtomicBool::new(false),
            stop_lock: Mutex::new(false),
            stop_cv: Condvar::new(),
            downlink_jitter: Mutex::new(AudioJitterBuffer::new(
                DOWNLINK_CHANNELS,
                DEFAULT_TARGET_PREFILL_FRAMES,
            )),
            uplink_mic_queue: Mutex::new(VecDeque::with_capacity(MAX_UPLINK_MIC_QUEUE_FRAMES)),
        });

        #[cfg(target_os = "android")]
        let (output_thread, input_thread) = if enable_output || enable_input {
            aaudio_backend::spawn_workers(Arc::clone(&shared), enable_output, enable_input)
        } else {
            (None, None)
        };

        Self {
            shared,
            #[cfg(target_os = "android")]
            output_thread,
            #[cfg(target_os = "android")]
            input_thread,
        }
    }

    /// Resets jitter buffer and microphone queues on stream/session boundaries.
    pub fn reset(&self) {
        if let Ok(mut jb) = self.shared.downlink_jitter.lock() {
            jb.reset();
        }
        if let Ok(mut q) = self.shared.uplink_mic_queue.lock() {
            q.clear();
        }
    }

    /// Updates live audio and microphone settings from the PC `SettingsSnapshot`
    /// or local headset menu controls.
    pub fn set_audio_config(
        &self,
        audio_enabled: bool,
        audio_volume_percent: u32,
        mic_enabled: bool,
        mic_gain_percent: u32,
    ) {
        let prev_audio = self
            .shared
            .audio_enabled
            .swap(audio_enabled, Ordering::Relaxed);
        self.shared
            .audio_volume_percent
            .store(audio_volume_percent.min(150), Ordering::Relaxed);
        let prev_mic = self.shared.mic_enabled.swap(mic_enabled, Ordering::Relaxed);
        self.shared
            .mic_gain_percent
            .store(mic_gain_percent.min(200), Ordering::Relaxed);

        if prev_audio && !audio_enabled {
            if let Ok(mut jb) = self.shared.downlink_jitter.lock() {
                jb.reset();
            }
        }
        if prev_mic && !mic_enabled {
            if let Ok(mut q) = self.shared.uplink_mic_queue.lock() {
                q.clear();
            }
        }
    }

    /// Enables or mutes downlink audio playback.
    pub fn set_audio_enabled(&self, enabled: bool) {
        let prev = self.shared.audio_enabled.swap(enabled, Ordering::Relaxed);
        if prev && !enabled {
            if let Ok(mut jb) = self.shared.downlink_jitter.lock() {
                jb.reset();
            }
        }
    }

    /// Sets downlink audio playback volume in percent (`0..=150`).
    pub fn set_audio_volume_percent(&self, percent: u32) {
        self.shared
            .audio_volume_percent
            .store(percent.min(150), Ordering::Relaxed);
    }

    /// Enables or mutes uplink microphone capture.
    pub fn set_mic_enabled(&self, enabled: bool) {
        let prev = self.shared.mic_enabled.swap(enabled, Ordering::Relaxed);
        if prev && !enabled {
            if let Ok(mut q) = self.shared.uplink_mic_queue.lock() {
                q.clear();
            }
        }
    }

    /// Sets uplink microphone gain in percent (`0..=200`).
    pub fn set_mic_gain_percent(&self, percent: u32) {
        self.shared
            .mic_gain_percent
            .store(percent.min(200), Ordering::Relaxed);
    }

    /// Pushes an incoming PC → Quest `Downlink` [`AudioPacket`] into the
    /// headset playback jitter buffer.
    pub fn push_downlink_packet(&self, packet: &AudioPacket<'_>) -> bool {
        let expected_bytes = (packet.frame_samples as usize)
            .saturating_mul(packet.channels as usize)
            .saturating_mul(2);
        if !matches!(packet.channels, 1 | 2)
            || packet.frame_samples == 0
            || packet.frame_samples > MAX_AUDIO_FRAME_SAMPLES
            || packet.payload.len() != expected_bytes
        {
            return false;
        }
        if !self.shared.audio_enabled.load(Ordering::Acquire) {
            return true;
        }
        if let Ok(mut jb) = self.shared.downlink_jitter.lock() {
            jb.push_packet(packet);
            true
        } else {
            false
        }
    }

    /// Pops one captured 5 ms mono microphone frame (`480 B`) ready to be
    /// wrapped in an `UplinkMic` [`AudioPacket`] and sent to the PC server.
    ///
    /// Microphone gain is applied once on the PC playback bridge (`LinuxAudioRuntime`)
    /// so full PCM16 dynamic range is preserved across UDP without double gain.
    pub fn try_pop_uplink_mic_frame(&self) -> Option<[u8; UPLINK_MIC_FRAME_BYTES]> {
        if !self.shared.mic_enabled.load(Ordering::Acquire) {
            return None;
        }
        self.shared.uplink_mic_queue.lock().ok()?.pop_front()
    }

    /// Injects a synthetic 5 ms mono microphone frame into the uplink queue
    /// (used by unit tests on host targets).
    pub fn inject_test_mic_frame(&self, frame: [u8; UPLINK_MIC_FRAME_BYTES]) {
        if !self.shared.mic_enabled.load(Ordering::Relaxed) {
            return;
        }
        if let Ok(mut q) = self.shared.uplink_mic_queue.lock() {
            if q.len() >= MAX_UPLINK_MIC_QUEUE_FRAMES {
                q.pop_front();
            }
            q.push_back(frame);
        }
    }

    /// Returns a snapshot of the headset downlink jitter buffer counters.
    pub fn downlink_stats(&self) -> AudioBufferStats {
        self.shared
            .downlink_jitter
            .lock()
            .map(|jb| jb.stats())
            .unwrap_or_default()
    }
}

impl Default for QuestAudioRuntime {
    fn default() -> Self {
        Self::start()
    }
}

impl Drop for QuestAudioRuntime {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Release);
        if let Ok(mut stopped) = self.shared.stop_lock.lock() {
            *stopped = true;
            self.shared.stop_cv.notify_all();
        }
        #[cfg(target_os = "android")]
        {
            if let Some(h) = self.output_thread.take() {
                let _ = h.join();
            }
            if let Some(h) = self.input_thread.take() {
                let _ = h.join();
            }
        }
    }
}

#[cfg(target_os = "android")]
mod aaudio_backend {
    use std::ffi::{c_int, c_void, CStr};
    use std::sync::atomic::Ordering;
    use std::sync::{Arc, OnceLock};
    use std::thread::{self, JoinHandle};
    use std::time::Duration;

    use snail_protocol::DEFAULT_AUDIO_SAMPLE_RATE_HZ;

    use super::{QuestSharedState, MAX_UPLINK_MIC_QUEUE_FRAMES};
    use crate::dsp::{
        apply_gain_pcm16_in_place, encode_pcm16_le, DOWNLINK_CHANNELS,
        DOWNLINK_FRAME_SAMPLES_TOTAL, UPLINK_MIC_CHANNELS, UPLINK_MIC_FRAME_BYTES,
        UPLINK_MIC_FRAME_SAMPLES_TOTAL,
    };

    const AAUDIO_OK: c_int = 0;
    const AAUDIO_DIRECTION_OUTPUT: c_int = 0;
    const AAUDIO_DIRECTION_INPUT: c_int = 1;
    const AAUDIO_FORMAT_PCM_I16: c_int = 1;
    const AAUDIO_SHARING_MODE_SHARED: c_int = 1;
    const AAUDIO_PERFORMANCE_MODE_LOW_LATENCY: c_int = 12;
    const AAUDIO_USAGE_GAME: c_int = 14;
    const AAUDIO_CONTENT_TYPE_MUSIC: c_int = 2;
    const AAUDIO_INPUT_PRESET_VOICE_COMMUNICATION: c_int = 7;

    type CreateBuilderFn = unsafe extern "C" fn(builder: *mut *mut c_void) -> c_int;
    type BuilderSetIntFn = unsafe extern "C" fn(builder: *mut c_void, value: c_int);
    type BuilderOpenStreamFn =
        unsafe extern "C" fn(builder: *mut c_void, stream: *mut *mut c_void) -> c_int;
    type BuilderDeleteFn = unsafe extern "C" fn(builder: *mut c_void) -> c_int;
    type StreamActionFn = unsafe extern "C" fn(stream: *mut c_void) -> c_int;
    type StreamQueryIntFn = unsafe extern "C" fn(stream: *mut c_void) -> c_int;
    type StreamWriteFn = unsafe extern "C" fn(
        stream: *mut c_void,
        buffer: *const c_void,
        num_frames: i32,
        timeout_nanoseconds: i64,
    ) -> c_int;
    type StreamReadFn = unsafe extern "C" fn(
        stream: *mut c_void,
        buffer: *mut c_void,
        num_frames: i32,
        timeout_nanoseconds: i64,
    ) -> c_int;

    struct AAudioApi {
        _handle: *mut c_void,
        create_builder: CreateBuilderFn,
        set_direction: BuilderSetIntFn,
        set_sample_rate: BuilderSetIntFn,
        set_channel_count: BuilderSetIntFn,
        set_format: BuilderSetIntFn,
        set_sharing_mode: BuilderSetIntFn,
        set_performance_mode: BuilderSetIntFn,
        set_usage: Option<BuilderSetIntFn>,
        set_content_type: Option<BuilderSetIntFn>,
        set_input_preset: Option<BuilderSetIntFn>,
        open_stream: BuilderOpenStreamFn,
        delete_builder: BuilderDeleteFn,
        get_sample_rate: Option<StreamQueryIntFn>,
        get_channel_count: Option<StreamQueryIntFn>,
        get_format: Option<StreamQueryIntFn>,
        request_start: StreamActionFn,
        request_stop: StreamActionFn,
        close_stream: StreamActionFn,
        write: StreamWriteFn,
        read: StreamReadFn,
    }

    // SAFETY: Dynamically loaded AAudio function pointers are immutable after initialization.
    unsafe impl Send for AAudioApi {}
    // SAFETY: Function pointers are read-only after `AAudioApi::load`.
    unsafe impl Sync for AAudioApi {}

    impl AAudioApi {
        fn load() -> Option<Arc<Self>> {
            static CACHED: OnceLock<Option<Arc<AAudioApi>>> = OnceLock::new();
            CACHED.get_or_init(Self::load_uncached).clone()
        }

        fn load_uncached() -> Option<Arc<Self>> {
            // SAFETY: Valid NUL-terminated C string literal for Android NDK `libaaudio.so`.
            let handle = unsafe { libc::dlopen(c"libaaudio.so".as_ptr(), libc::RTLD_NOW) };
            if handle.is_null() {
                return None;
            }
            unsafe fn sym<T>(handle: *mut c_void, name: &CStr) -> Option<T> {
                // SAFETY: `handle` is non-null and `name` is NUL-terminated.
                let ptr = unsafe { libc::dlsym(handle, name.as_ptr()) };
                if ptr.is_null() {
                    None
                } else {
                    // SAFETY: Caller specifies matching C ABI function pointer type `T`.
                    Some(unsafe { std::mem::transmute_copy(&ptr) })
                }
            }
            // SAFETY: Resolving documented Android NDK AAudio C ABI symbols.
            let loaded = unsafe {
                (|| {
                    Some(Arc::new(Self {
                        _handle: handle,
                        create_builder: sym(handle, c"AAudio_createStreamBuilder")?,
                        set_direction: sym(handle, c"AAudioStreamBuilder_setDirection")?,
                        set_sample_rate: sym(handle, c"AAudioStreamBuilder_setSampleRate")?,
                        set_channel_count: sym(handle, c"AAudioStreamBuilder_setChannelCount")?,
                        set_format: sym(handle, c"AAudioStreamBuilder_setFormat")?,
                        set_sharing_mode: sym(handle, c"AAudioStreamBuilder_setSharingMode")?,
                        set_performance_mode: sym(
                            handle,
                            c"AAudioStreamBuilder_setPerformanceMode",
                        )?,
                        set_usage: sym(handle, c"AAudioStreamBuilder_setUsage"),
                        set_content_type: sym(handle, c"AAudioStreamBuilder_setContentType"),
                        set_input_preset: sym(handle, c"AAudioStreamBuilder_setInputPreset"),
                        open_stream: sym(handle, c"AAudioStreamBuilder_openStream")?,
                        delete_builder: sym(handle, c"AAudioStreamBuilder_delete")?,
                        get_sample_rate: sym(handle, c"AAudioStream_getSampleRate"),
                        get_channel_count: sym(handle, c"AAudioStream_getChannelCount"),
                        get_format: sym(handle, c"AAudioStream_getFormat"),
                        request_start: sym(handle, c"AAudioStream_requestStart")?,
                        request_stop: sym(handle, c"AAudioStream_requestStop")?,
                        close_stream: sym(handle, c"AAudioStream_close")?,
                        write: sym(handle, c"AAudioStream_write")?,
                        read: sym(handle, c"AAudioStream_read")?,
                    }))
                })()
            };
            if loaded.is_none() {
                // SAFETY: Close dlopen handle if required symbols were missing.
                unsafe {
                    libc::dlclose(handle);
                }
            }
            loaded
        }

        fn open_configured_stream(&self, direction: c_int, channels: c_int) -> Option<*mut c_void> {
            let mut builder: *mut c_void = std::ptr::null_mut();
            // SAFETY: Passing valid pointer to receive a newly allocated `AAudioStreamBuilder`.
            if unsafe { (self.create_builder)(&mut builder) } != AAUDIO_OK || builder.is_null() {
                return None;
            }
            // SAFETY: `builder` is a valid `AAudioStreamBuilder*`.
            unsafe {
                (self.set_direction)(builder, direction);
                (self.set_sample_rate)(builder, c_int::from(DEFAULT_AUDIO_SAMPLE_RATE_HZ));
                (self.set_channel_count)(builder, channels);
                (self.set_format)(builder, AAUDIO_FORMAT_PCM_I16);
                (self.set_sharing_mode)(builder, AAUDIO_SHARING_MODE_SHARED);
                (self.set_performance_mode)(builder, AAUDIO_PERFORMANCE_MODE_LOW_LATENCY);
                if direction == AAUDIO_DIRECTION_OUTPUT {
                    if let Some(set_usage) = self.set_usage {
                        set_usage(builder, AAUDIO_USAGE_GAME);
                    }
                    if let Some(set_content) = self.set_content_type {
                        set_content(builder, AAUDIO_CONTENT_TYPE_MUSIC);
                    }
                } else if let Some(set_preset) = self.set_input_preset {
                    set_preset(builder, AAUDIO_INPUT_PRESET_VOICE_COMMUNICATION);
                }
            }
            let mut stream: *mut c_void = std::ptr::null_mut();
            // SAFETY: Opening the configured stream and then deleting the builder regardless of outcome.
            let open_rc = unsafe { (self.open_stream)(builder, &mut stream) };
            // SAFETY: `builder` is deleted exactly once after `openStream`.
            unsafe {
                let _ = (self.delete_builder)(builder);
            }
            if open_rc != AAUDIO_OK || stream.is_null() {
                return None;
            }
            // Verify granted stream format/rate/channels match PCM16 48 kHz expectations.
            let params_ok = unsafe {
                let rate_ok = self
                    .get_sample_rate
                    .is_none_or(|f| f(stream) == c_int::from(DEFAULT_AUDIO_SAMPLE_RATE_HZ));
                let ch_ok = self.get_channel_count.is_none_or(|f| f(stream) == channels);
                let fmt_ok = self
                    .get_format
                    .is_none_or(|f| f(stream) == AAUDIO_FORMAT_PCM_I16);
                rate_ok && ch_ok && fmt_ok
            };
            if !params_ok {
                // SAFETY: Closing stream with incompatible HAL parameters.
                unsafe {
                    let _ = (self.close_stream)(stream);
                }
                return None;
            }
            if direction == AAUDIO_DIRECTION_OUTPUT {
                // Pre-fill 1 silence frame before starting to avoid immediate startup underrun.
                let silence = [0_i16; DOWNLINK_FRAME_SAMPLES_TOTAL];
                let frames = (DOWNLINK_FRAME_SAMPLES_TOTAL / usize::from(DOWNLINK_CHANNELS)) as i32;
                // SAFETY: `stream` is open and `silence` has `frames * 2` valid `i16` elements.
                unsafe {
                    let _ = (self.write)(stream, silence.as_ptr().cast::<c_void>(), frames, 0);
                }
            }
            // SAFETY: `stream` is a valid open `AAudioStream*`.
            if unsafe { (self.request_start)(stream) } != AAUDIO_OK {
                // SAFETY: Closing `stream` on start failure.
                unsafe {
                    let _ = (self.close_stream)(stream);
                }
                return None;
            }
            Some(stream)
        }
    }

    fn sleep_interruptible(shared: &QuestSharedState, duration: Duration) {
        if let Ok(guard) = shared.stop_lock.lock() {
            if !*guard {
                let _ = shared.stop_cv.wait_timeout(guard, duration);
            }
        }
    }

    pub(super) fn spawn_workers(
        shared: Arc<QuestSharedState>,
        enable_output: bool,
        enable_input: bool,
    ) -> (Option<JoinHandle<()>>, Option<JoinHandle<()>>) {
        let Some(api) = AAudioApi::load() else {
            return (None, None);
        };
        let out_handle = if enable_output {
            let out_api = Arc::clone(&api);
            let out_shared = Arc::clone(&shared);
            thread::Builder::new()
                .name("snail-aaudio-out".to_string())
                .spawn(move || output_loop(out_api, out_shared))
                .ok()
        } else {
            None
        };

        let in_handle = if enable_input {
            thread::Builder::new()
                .name("snail-aaudio-mic".to_string())
                .spawn(move || input_loop(api, shared))
                .ok()
        } else {
            None
        };

        (out_handle, in_handle)
    }

    fn output_loop(api: Arc<AAudioApi>, shared: Arc<QuestSharedState>) {
        let mut stream: Option<*mut c_void> = None;
        let mut samples = [0_i16; DOWNLINK_FRAME_SAMPLES_TOTAL + 4];
        let timeout_ns: i64 = 20_000_000; // 20 ms
        let ch = usize::from(DOWNLINK_CHANNELS);

        while !shared.stop.load(Ordering::Acquire) {
            if stream.is_none() {
                stream = api.open_configured_stream(
                    AAUDIO_DIRECTION_OUTPUT,
                    c_int::from(DOWNLINK_CHANNELS),
                );
                if stream.is_none() {
                    sleep_interruptible(&shared, Duration::from_millis(250));
                    continue;
                }
            }
            let raw_stream = stream.unwrap();
            let count = if shared.audio_enabled.load(Ordering::Acquire) {
                let n = shared
                    .downlink_jitter
                    .lock()
                    .map(|mut jb| jb.pop_frame_i16(&mut samples))
                    .unwrap_or(DOWNLINK_FRAME_SAMPLES_TOTAL);
                let vol = shared.audio_volume_percent.load(Ordering::Relaxed);
                apply_gain_pcm16_in_place(&mut samples[..n], vol);
                n
            } else {
                samples[..DOWNLINK_FRAME_SAMPLES_TOTAL].fill(0);
                DOWNLINK_FRAME_SAMPLES_TOTAL
            };

            let total_frames = (count / ch) as i32;
            let mut offset_frames: i32 = 0;
            let mut failed = false;
            while offset_frames < total_frames && !shared.stop.load(Ordering::Acquire) {
                let remaining = total_frames - offset_frames;
                let ptr = samples[(offset_frames as usize) * ch..].as_ptr();
                // SAFETY: `raw_stream` is a valid started `AAudioStream*` and `ptr` points to `remaining * ch` valid `i16` elements.
                let written = unsafe {
                    (api.write)(raw_stream, ptr.cast::<c_void>(), remaining, timeout_ns)
                };
                if written < 0 {
                    failed = true;
                    break;
                }
                if written == 0 {
                    break;
                }
                offset_frames += written;
            }
            if failed {
                // Stream disconnected (e.g., Bluetooth headphones or audio route changed); reopen.
                // SAFETY: Stopping and closing `raw_stream` before reopening.
                unsafe {
                    let _ = (api.request_stop)(raw_stream);
                    let _ = (api.close_stream)(raw_stream);
                }
                stream = None;
                sleep_interruptible(&shared, Duration::from_millis(50));
            }
        }

        if let Some(raw_stream) = stream {
            // SAFETY: Cleanly stopping and closing output `AAudioStream` on shutdown.
            unsafe {
                let _ = (api.request_stop)(raw_stream);
                let _ = (api.close_stream)(raw_stream);
            }
        }
    }

    fn input_loop(api: Arc<AAudioApi>, shared: Arc<QuestSharedState>) {
        let mut stream: Option<*mut c_void> = None;
        let mut samples = [0_i16; UPLINK_MIC_FRAME_SAMPLES_TOTAL];
        let mut pcm_bytes = [0_u8; UPLINK_MIC_FRAME_BYTES];
        let timeout_ns: i64 = 25_000_000; // 25 ms
        let mut open_backoff_ms: u64 = 200;

        while !shared.stop.load(Ordering::Acquire) {
            if !shared.mic_enabled.load(Ordering::Acquire) {
                if let Some(raw_stream) = stream.take() {
                    // SAFETY: Stopping and closing mic stream while microphone is disabled.
                    unsafe {
                        let _ = (api.request_stop)(raw_stream);
                        let _ = (api.close_stream)(raw_stream);
                    }
                }
                open_backoff_ms = 200;
                sleep_interruptible(&shared, Duration::from_millis(50));
                continue;
            }

            if stream.is_none() {
                stream = api.open_configured_stream(
                    AAUDIO_DIRECTION_INPUT,
                    c_int::from(UPLINK_MIC_CHANNELS),
                );
                if stream.is_none() {
                    // RECORD_AUDIO runtime permission may still be pending user approval.
                    sleep_interruptible(&shared, Duration::from_millis(open_backoff_ms));
                    open_backoff_ms = (open_backoff_ms * 2).min(2000);
                    continue;
                }
                open_backoff_ms = 200;
            }

            let raw_stream = stream.unwrap();
            let target_frames = UPLINK_MIC_FRAME_SAMPLES_TOTAL as i32;
            let mut acc_frames: i32 = 0;
            let mut failed = false;
            while acc_frames < target_frames
                && !shared.stop.load(Ordering::Acquire)
                && shared.mic_enabled.load(Ordering::Acquire)
            {
                let remaining = target_frames - acc_frames;
                let ptr = samples[acc_frames as usize..].as_mut_ptr();
                // SAFETY: `raw_stream` is a valid started input `AAudioStream*` and `ptr` has space for `remaining` mono `i16` frames.
                let read_frames = unsafe {
                    (api.read)(raw_stream, ptr.cast::<c_void>(), remaining, timeout_ns)
                };
                if read_frames < 0 {
                    failed = true;
                    break;
                }
                acc_frames += read_frames;
            }
            if failed {
                // SAFETY: Closing disconnected input stream so it reopens cleanly.
                unsafe {
                    let _ = (api.request_stop)(raw_stream);
                    let _ = (api.close_stream)(raw_stream);
                }
                stream = None;
                sleep_interruptible(&shared, Duration::from_millis(100));
                continue;
            }
            if acc_frames < target_frames {
                continue;
            }

            encode_pcm16_le(&samples, &mut pcm_bytes);
            if let Ok(mut q) = shared.uplink_mic_queue.lock() {
                if q.len() >= MAX_UPLINK_MIC_QUEUE_FRAMES {
                    q.pop_front();
                }
                q.push_back(pcm_bytes);
            }
        }

        if let Some(raw_stream) = stream {
            // SAFETY: Cleanly stopping and closing input `AAudioStream` on shutdown.
            unsafe {
                let _ = (api.request_stop)(raw_stream);
                let _ = (api.close_stream)(raw_stream);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use snail_protocol::{AudioCodecId, AudioDirection, Sequence, StreamId};

    #[test]
    fn quest_audio_runtime_buffers_downlink_and_forwards_raw_uplink_mic() {
        let rt = QuestAudioRuntime::start();
        let stream_id = StreamId::new(1).unwrap();
        let payload = [0_u8; 960];
        for seq in 0..3 {
            let pkt = AudioPacket {
                sequence: Sequence::new(seq),
                stream_id,
                direction: AudioDirection::Downlink,
                codec: AudioCodecId::PcmS16Le,
                channels: 2,
                sample_rate_hz: 48_000,
                frame_samples: 240,
                payload: &payload,
            };
            assert!(rt.push_downlink_packet(&pkt));
        }
        assert_eq!(rt.downlink_stats().received_frames, 3);

        let mut mic_frame = [0_u8; UPLINK_MIC_FRAME_BYTES];
        mic_frame[0] = 0xe8; // 1000 in LE i16
        mic_frame[1] = 0x03;
        rt.set_audio_config(true, 100, true, 150);
        rt.inject_test_mic_frame(mic_frame);
        // Mic gain is applied once on the PC side so raw PCM16 headroom is preserved over UDP.
        let popped = rt.try_pop_uplink_mic_frame().expect("mic frame queued");
        assert_eq!(i16::from_le_bytes([popped[0], popped[1]]), 1000);
    }
}
