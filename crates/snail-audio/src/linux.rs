//! Linux PipeWire / PulseAudio virtual audio drivers (`snailXR (Audio)` and
//! `snailXR (Microphone)`), automatic default sink/source switching, and
//! runtime `libpulse-simple.so.0` 5 ms PCM streaming (ADR-0012, RFC-0008 §5).

use std::collections::VecDeque;
use std::ffi::{c_char, c_int, c_void, CStr, CString};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use snail_protocol::{
    AudioPacket, AUDIO_VOLUME_DEFAULT_PERCENT, DEFAULT_AUDIO_FRAME_SAMPLES,
    DEFAULT_AUDIO_SAMPLE_RATE_HZ, MIC_GAIN_DEFAULT_PERCENT,
};

use crate::dsp::{
    apply_gain_le_bytes_in_place, decode_pcm16_le, peak_and_rms_dbfs, SineGenerator,
    DOWNLINK_CHANNELS, DOWNLINK_FRAME_BYTES, UPLINK_MIC_CHANNELS, UPLINK_MIC_FRAME_BYTES,
};
use crate::jitter::{AudioBufferStats, AudioJitterBuffer, DEFAULT_TARGET_PREFILL_FRAMES};

/// Internal PulseAudio/PipeWire sink name for PC → Quest audio.
pub const SNAILXR_AUDIO_SINK_NAME: &str = "snailxr_audio";

static SHUTDOWN_SIGNALED: AtomicBool = AtomicBool::new(false);

extern "C" fn handle_shutdown_signal(_sig: c_int) {
    SHUTDOWN_SIGNALED.store(true, Ordering::Release);
}

/// Installs async-signal-safe `SIGINT`/`SIGTERM` handlers so `snail-server`
/// can unwind cleanly and restore default audio routing on Ctrl-C / `SIGTERM`.
pub fn install_shutdown_signal_handlers() {
    SHUTDOWN_SIGNALED.store(false, Ordering::Release);
    // SAFETY: `handle_shutdown_signal` only performs an async-signal-safe atomic store.
    unsafe {
        libc::signal(
            libc::SIGINT,
            handle_shutdown_signal as *const () as libc::sighandler_t,
        );
        libc::signal(
            libc::SIGTERM,
            handle_shutdown_signal as *const () as libc::sighandler_t,
        );
    }
}

/// Returns `true` once `SIGINT` or `SIGTERM` has been observed.
pub fn shutdown_signaled() -> bool {
    SHUTDOWN_SIGNALED.load(Ordering::Acquire)
}

/// User-facing description shown in desktop sound settings and SteamVR/OpenXR.
pub const SNAILXR_AUDIO_DESCRIPTION: &str = "snailXR (Audio)";

/// Monitor source of [`SNAILXR_AUDIO_SINK_NAME`] captured by `snail-server`.
pub const SNAILXR_AUDIO_MONITOR_SOURCE: &str = "snailxr_audio.monitor";

/// Internal null-sink bridge that `snail-server` writes Quest microphone PCM into.
pub const SNAILXR_MIC_BRIDGE_SINK_NAME: &str = "snailxr_mic_bridge";

/// Internal PulseAudio/PipeWire source name for Quest → PC microphone audio.
pub const SNAILXR_MIC_SOURCE_NAME: &str = "snailxr_microphone";

/// User-facing description shown in desktop sound settings, Proton/Wine, and VRChat.
pub const SNAILXR_MIC_DESCRIPTION: &str = "snailXR (Microphone)";

const MAX_DOWNLINK_QUEUE_FRAMES: usize = 16;

/// Summary returned by `snail-server audio-check` after verifying virtual device
/// creation, default routing switch/restore, and 48 kHz PCM loopback.
#[derive(Clone, Debug, PartialEq)]
pub struct LinuxAudioCheckReport {
    /// Virtual speaker sink name and description verified in `pactl`.
    pub audio_sink: String,
    /// Virtual microphone source name and description verified in `pactl`.
    pub mic_source: String,
    /// Host default sink before and after restoration.
    pub restored_default_sink: Option<String>,
    /// Host default source before and after restoration.
    pub restored_default_source: Option<String>,
    /// Peak dBFS measured on `snailXR (Audio)` 440 Hz loopback capture.
    pub audio_loopback_peak_dbfs: f32,
    /// RMS dBFS measured on `snailXR (Audio)` 440 Hz loopback capture.
    pub audio_loopback_rms_dbfs: f32,
    /// Peak dBFS measured on `snailXR (Microphone)` 440 Hz loopback capture.
    pub mic_loopback_peak_dbfs: f32,
    /// RMS dBFS measured on `snailXR (Microphone)` 440 Hz loopback capture.
    pub mic_loopback_rms_dbfs: f32,
}

/// Owns the PipeWire / PulseAudio virtual modules for `snailXR (Audio)` and
/// `snailXR (Microphone)` and restores the user's previous default sink/source
/// on disconnect or [`Drop`].
#[derive(Debug)]
pub struct LinuxVirtualAudioDevices {
    audio_sink_module_id: Option<u32>,
    mic_bridge_module_id: Option<u32>,
    mic_source_module_id: Option<u32>,
    previous_default_sink: Option<String>,
    previous_default_source: Option<String>,
    sink_switched: bool,
    source_switched: bool,
}

impl LinuxVirtualAudioDevices {
    /// Loads the `snailXR (Audio)` and `snailXR (Microphone)` virtual drivers
    /// via `pactl`, cleaning up any stale SnailXR modules from a previous crash first.
    ///
    /// When `switch_defaults_now` is `true`, immediately switches the OS default
    /// sink and source to `snailXR (Audio)` and `snailXR (Microphone)`.
    pub fn create(switch_defaults_now: bool) -> Result<Self, String> {
        Self::cleanup_stale_modules();

        let previous_default_sink = Self::query_default_device("get-default-sink")
            .filter(|name| !name.starts_with("snailxr_"));
        let previous_default_source = Self::query_default_device("get-default-source")
            .filter(|name| !name.starts_with("snailxr_"));

        let audio_sink_module_id = Self::load_module(&[
            "load-module",
            "module-null-sink",
            &format!("sink_name={SNAILXR_AUDIO_SINK_NAME}"),
            "rate=48000",
            "channels=2",
            "format=s16le",
            "channel_map=front-left,front-right",
            &format!(
                "sink_properties=\"device.description='{SNAILXR_AUDIO_DESCRIPTION}' node.description='{SNAILXR_AUDIO_DESCRIPTION}' media.class='Audio/Sink' device.icon_name='audio-headset'\""
            ),
        ])?;

        let mic_bridge_module_id = match Self::load_module(&[
            "load-module",
            "module-null-sink",
            &format!("sink_name={SNAILXR_MIC_BRIDGE_SINK_NAME}"),
            "rate=48000",
            "channels=1",
            "format=s16le",
            "channel_map=mono",
            "sink_properties=\"device.description='snailXR Mic Bridge (Internal)' node.description='snailXR Mic Bridge (Internal)'\"",
        ]) {
            Ok(id) => id,
            Err(err) => {
                let _ = Self::unload_module(audio_sink_module_id);
                return Err(err);
            }
        };

        let mic_source_module_id = match Self::load_module(&[
            "load-module",
            "module-remap-source",
            &format!("master={SNAILXR_MIC_BRIDGE_SINK_NAME}.monitor"),
            &format!("source_name={SNAILXR_MIC_SOURCE_NAME}"),
            "rate=48000",
            "channels=1",
            "channel_map=mono",
            "remix=no",
            &format!(
                "source_properties=\"device.description='{SNAILXR_MIC_DESCRIPTION}' node.description='{SNAILXR_MIC_DESCRIPTION}' device.class='sound' media.class='Audio/Source' device.icon_name='audio-input-microphone'\""
            ),
        ]) {
            Ok(id) => id,
            Err(err) => {
                let _ = Self::unload_module(mic_bridge_module_id);
                let _ = Self::unload_module(audio_sink_module_id);
                return Err(err);
            }
        };

        // Ensure virtual devices start unmuted at 100% (unity) volume.
        let _ = Self::run_pactl(&["set-sink-mute", SNAILXR_AUDIO_SINK_NAME, "0"]);
        let _ = Self::run_pactl(&["set-sink-volume", SNAILXR_AUDIO_SINK_NAME, "65536"]);
        let _ = Self::run_pactl(&["set-sink-mute", SNAILXR_MIC_BRIDGE_SINK_NAME, "0"]);
        let _ = Self::run_pactl(&["set-sink-volume", SNAILXR_MIC_BRIDGE_SINK_NAME, "65536"]);
        let _ = Self::run_pactl(&["set-source-mute", SNAILXR_MIC_SOURCE_NAME, "0"]);
        let _ = Self::run_pactl(&["set-source-volume", SNAILXR_MIC_SOURCE_NAME, "65536"]);

        let mut devices = Self {
            audio_sink_module_id: Some(audio_sink_module_id),
            mic_bridge_module_id: Some(mic_bridge_module_id),
            mic_source_module_id: Some(mic_source_module_id),
            previous_default_sink,
            previous_default_source,
            sink_switched: false,
            source_switched: false,
        };

        if switch_defaults_now {
            devices.activate_default_routing()?;
        }

        Ok(devices)
    }

    /// Switches the Linux default audio output to `snailXR (Audio)` and default
    /// microphone input to `snailXR (Microphone)`, and moves active playback
    /// streams to `snailXR (Audio)` (excluding internal SnailXR mic-bridge streams).
    pub fn activate_default_routing(&mut self) -> Result<(), String> {
        self.activate_default_routing_for(true, true, true)
    }

    /// Selectively switches default sink and/or default source, optionally moving
    /// existing playback sink-inputs to `snailXR (Audio)`.
    pub fn activate_default_routing_for(
        &mut self,
        switch_sink: bool,
        switch_source: bool,
        move_existing_streams: bool,
    ) -> Result<(), String> {
        if switch_sink {
            if !self.sink_switched {
                if let Some(current_sink) = Self::query_default_device("get-default-sink") {
                    if !current_sink.starts_with("snailxr_") {
                        self.previous_default_sink = Some(current_sink);
                    }
                }
            }
            Self::run_pactl(&["set-default-sink", SNAILXR_AUDIO_SINK_NAME])?;
            self.sink_switched = true;
            if move_existing_streams {
                Self::move_active_sink_inputs_to(SNAILXR_AUDIO_SINK_NAME);
            }
        }
        if switch_source {
            if !self.source_switched {
                if let Some(current_source) = Self::query_default_device("get-default-source") {
                    if !current_source.starts_with("snailxr_") {
                        self.previous_default_source = Some(current_source);
                    }
                }
            }
            Self::run_pactl(&["set-default-source", SNAILXR_MIC_SOURCE_NAME])?;
            self.source_switched = true;
        }
        Ok(())
    }

    /// Restores the user's previous default audio sink and microphone source.
    pub fn restore_default_routing(&mut self) {
        if self.sink_switched {
            if let Some(ref prev_sink) = self.previous_default_sink {
                let _ = Self::run_pactl(&["set-default-sink", prev_sink]);
                Self::move_active_sink_inputs_to(prev_sink);
            }
            self.sink_switched = false;
        }
        if self.source_switched {
            if let Some(ref prev_source) = self.previous_default_source {
                let _ = Self::run_pactl(&["set-default-source", prev_source]);
            }
            self.source_switched = false;
        }
    }

    /// Restores defaults and unloads all virtual modules early (used before
    /// joining blocking `pa_simple` threads so PipeWire unblocks `pa_simple_read`).
    pub fn teardown_modules(&mut self) {
        self.restore_default_routing();
        if let Some(id) = self.mic_source_module_id.take() {
            let _ = Self::unload_module(id);
        }
        if let Some(id) = self.mic_bridge_module_id.take() {
            let _ = Self::unload_module(id);
        }
        if let Some(id) = self.audio_sink_module_id.take() {
            let _ = Self::unload_module(id);
        }
    }

    /// Verifies that `snailxr_audio` and `snailxr_microphone` are currently
    /// registered in the PulseAudio / PipeWire server.
    pub fn verify_devices_present(&self) -> Result<(String, String), String> {
        let sinks = Self::run_pactl(&["list", "short", "sinks"])?;
        let sources = Self::run_pactl(&["list", "short", "sources"])?;
        let sink_line = sinks
            .lines()
            .find(|line| line.contains(SNAILXR_AUDIO_SINK_NAME))
            .ok_or_else(|| format!("virtual sink {SNAILXR_AUDIO_SINK_NAME} not found in pactl"))?
            .to_string();
        let source_line = sources
            .lines()
            .find(|line| line.contains(SNAILXR_MIC_SOURCE_NAME))
            .ok_or_else(|| format!("virtual source {SNAILXR_MIC_SOURCE_NAME} not found in pactl"))?
            .to_string();
        Ok((sink_line, source_line))
    }

    /// Returns the saved pre-SnailXR default sink and source names.
    pub fn previous_defaults(&self) -> (Option<String>, Option<String>) {
        (
            self.previous_default_sink.clone(),
            self.previous_default_source.clone(),
        )
    }

    fn cleanup_stale_modules() {
        let Ok(output) = Self::run_pactl(&["list", "short", "modules"]) else {
            return;
        };
        let mut stale_ids = Vec::new();
        for line in output.lines() {
            if line.contains(SNAILXR_AUDIO_SINK_NAME)
                || line.contains(SNAILXR_MIC_BRIDGE_SINK_NAME)
                || line.contains(SNAILXR_MIC_SOURCE_NAME)
            {
                if let Some(first_field) = line.split_whitespace().next() {
                    if let Ok(id) = first_field.parse::<u32>() {
                        stale_ids.push(id);
                    }
                }
            }
        }
        // Unload in reverse order so remap-source unloads before its master null-sink.
        for id in stale_ids.into_iter().rev() {
            let _ = Self::unload_module(id);
        }
    }

    fn find_sink_index(sink_name: &str) -> Option<String> {
        let sinks = Self::run_pactl(&["list", "short", "sinks"]).ok()?;
        for line in sinks.lines() {
            let mut cols = line.split_whitespace();
            let idx = cols.next()?;
            let name = cols.next()?;
            if name == sink_name {
                return Some(idx.to_string());
            }
        }
        None
    }

    fn move_active_sink_inputs_to(target_sink: &str) {
        let mic_bridge_idx = Self::find_sink_index(SNAILXR_MIC_BRIDGE_SINK_NAME);
        let target_idx = Self::find_sink_index(target_sink);
        let Ok(list) = Self::run_pactl(&["list", "short", "sink-inputs"]) else {
            return;
        };
        for line in list.lines() {
            let mut cols = line.split_whitespace();
            let Some(id_str) = cols.next() else {
                continue;
            };
            let sink_idx = cols.next();
            if !id_str.chars().all(|c| c.is_ascii_digit()) {
                continue;
            }
            // Never relocate internal SnailXR microphone bridge streams onto
            // `snailxr_audio` or the user's speakers (prevents mic silence & feedback loop).
            if let (Some(cur), Some(bridge)) = (sink_idx, mic_bridge_idx.as_deref()) {
                if cur == bridge {
                    continue;
                }
            }
            if let (Some(cur), Some(dst)) = (sink_idx, target_idx.as_deref()) {
                if cur == dst {
                    continue;
                }
            }
            let _ = Self::run_pactl(&["move-sink-input", id_str, target_sink]);
        }
    }

    fn query_default_device(subcmd: &str) -> Option<String> {
        let out = Self::run_pactl(&[subcmd]).ok()?;
        let trimmed = out.trim();
        if trimmed.is_empty() || trimmed == "@DEFAULT_SINK@" || trimmed == "@DEFAULT_SOURCE@" {
            None
        } else {
            Some(trimmed.to_string())
        }
    }

    fn load_module(args: &[&str]) -> Result<u32, String> {
        let out = Self::run_pactl(args)?;
        out.trim().parse::<u32>().map_err(|err| {
            format!(
                "failed to parse pactl module ID from {:?}: {err}",
                out.trim()
            )
        })
    }

    fn unload_module(id: u32) -> Result<(), String> {
        let id_str = id.to_string();
        Self::run_pactl(&["unload-module", &id_str]).map(|_| ())
    }

    fn run_pactl(args: &[&str]) -> Result<String, String> {
        let output = Command::new("pactl")
            .args(args)
            .output()
            .map_err(|err| format!("failed to execute pactl {:?}: {err}", args))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(format!(
                "pactl {:?} exited with {}: {}",
                args,
                output.status,
                stderr.trim()
            ));
        }
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    }
}

impl Drop for LinuxVirtualAudioDevices {
    fn drop(&mut self) {
        self.teardown_modules();
    }
}

// --- Runtime dynamic FFI for libpulse-simple.so.0 ---

const PA_SAMPLE_S16LE: c_int = 3;
const PA_STREAM_PLAYBACK: c_int = 1;
const PA_STREAM_RECORD: c_int = 2;

#[repr(C)]
struct PaSampleSpec {
    format: c_int,
    rate: u32,
    channels: u8,
}

#[repr(C)]
struct PaBufferAttr {
    maxlength: u32,
    tlength: u32,
    prebuf: u32,
    minreq: u32,
    fragsize: u32,
}

type PaSimpleNewFn = unsafe extern "C" fn(
    server: *const c_char,
    name: *const c_char,
    dir: c_int,
    dev: *const c_char,
    stream_name: *const c_char,
    ss: *const PaSampleSpec,
    map: *const c_void,
    attr: *const PaBufferAttr,
    error: *mut c_int,
) -> *mut c_void;

type PaSimpleFreeFn = unsafe extern "C" fn(s: *mut c_void);
type PaSimpleReadFn = unsafe extern "C" fn(
    s: *mut c_void,
    data: *mut c_void,
    bytes: usize,
    error: *mut c_int,
) -> c_int;
type PaSimpleWriteFn = unsafe extern "C" fn(
    s: *mut c_void,
    data: *const c_void,
    bytes: usize,
    error: *mut c_int,
) -> c_int;
type PaSimpleFlushFn = unsafe extern "C" fn(s: *mut c_void, error: *mut c_int) -> c_int;
type PaStrerrorFn = unsafe extern "C" fn(error: c_int) -> *const c_char;

struct PulseSimpleApi {
    _handle: *mut c_void,
    _pulse_handle: *mut c_void,
    pa_simple_new: PaSimpleNewFn,
    pa_simple_free: PaSimpleFreeFn,
    pa_simple_read: PaSimpleReadFn,
    pa_simple_write: PaSimpleWriteFn,
    pa_simple_flush: PaSimpleFlushFn,
    pa_strerror: Option<PaStrerrorFn>,
}

// SAFETY: The dynamically loaded function pointers and dlopen handles are immutable
// after initialization and thread-safe per PulseAudio's `pa_simple` specification
// as long as each `pa_simple*` stream instance is used by one thread at a time.
unsafe impl Send for PulseSimpleApi {}
// SAFETY: Function pointers are read-only after `PulseSimpleApi::load`.
unsafe impl Sync for PulseSimpleApi {}

impl PulseSimpleApi {
    fn load() -> Result<Arc<Self>, String> {
        static CACHED: OnceLock<Result<Arc<PulseSimpleApi>, String>> = OnceLock::new();
        CACHED.get_or_init(Self::load_uncached).clone()
    }

    fn load_uncached() -> Result<Arc<Self>, String> {
        let lib_names = [c"libpulse-simple.so.0", c"libpulse-simple.so"];
        let mut handle = std::ptr::null_mut();
        for name in lib_names {
            // SAFETY: `name` is a valid NUL-terminated C string literal.
            let h = unsafe { libc::dlopen(name.as_ptr(), libc::RTLD_NOW) };
            if !h.is_null() {
                handle = h;
                break;
            }
        }
        if handle.is_null() {
            return Err("could not dlopen libpulse-simple.so.0".to_string());
        }

        // SAFETY: Valid NUL-terminated C string literal for optional error string lookup.
        let pulse_handle = unsafe { libc::dlopen(c"libpulse.so.0".as_ptr(), libc::RTLD_NOW) };

        unsafe fn load_sym<T>(handle: *mut c_void, sym: &CStr) -> Result<T, String> {
            // SAFETY: `handle` is a valid non-null dlopen handle and `sym` is NUL-terminated.
            let ptr = unsafe { libc::dlsym(handle, sym.as_ptr()) };
            if ptr.is_null() {
                return Err(format!("missing symbol {:?} in libpulse-simple", sym));
            }
            // SAFETY: Caller specifies the exact C ABI function pointer type `T`.
            Ok(unsafe { std::mem::transmute_copy(&ptr) })
        }

        let load_all = || -> Result<_, String> {
            // SAFETY: Loading documented `pa_simple_*` C ABI entry points from `libpulse-simple.so.0`.
            unsafe {
                Ok((
                    load_sym::<PaSimpleNewFn>(handle, c"pa_simple_new")?,
                    load_sym::<PaSimpleFreeFn>(handle, c"pa_simple_free")?,
                    load_sym::<PaSimpleReadFn>(handle, c"pa_simple_read")?,
                    load_sym::<PaSimpleWriteFn>(handle, c"pa_simple_write")?,
                    load_sym::<PaSimpleFlushFn>(handle, c"pa_simple_flush")?,
                ))
            }
        };
        let (pa_simple_new, pa_simple_free, pa_simple_read, pa_simple_write, pa_simple_flush) =
            match load_all() {
                Ok(syms) => syms,
                Err(err) => {
                    // SAFETY: Clean up dlopen handles on symbol-resolution failure.
                    unsafe {
                        if !pulse_handle.is_null() {
                            libc::dlclose(pulse_handle);
                        }
                        libc::dlclose(handle);
                    }
                    return Err(err);
                }
            };

        let pa_strerror = if !pulse_handle.is_null() {
            // SAFETY: Loading `pa_strerror` from `libpulse.so.0`.
            unsafe { load_sym::<PaStrerrorFn>(pulse_handle, c"pa_strerror").ok() }
        } else {
            None
        };

        Ok(Arc::new(Self {
            _handle: handle,
            _pulse_handle: pulse_handle,
            pa_simple_new,
            pa_simple_free,
            pa_simple_read,
            pa_simple_write,
            pa_simple_flush,
            pa_strerror,
        }))
    }

    fn strerror(&self, err: c_int) -> String {
        if let Some(f) = self.pa_strerror {
            // SAFETY: `pa_strerror` returns a static NUL-terminated string for any int code.
            let ptr = unsafe { f(err) };
            if !ptr.is_null() {
                // SAFETY: `ptr` is non-null and NUL-terminated.
                return unsafe { CStr::from_ptr(ptr) }
                    .to_string_lossy()
                    .into_owned();
            }
        }
        format!("pa_error({err})")
    }
}

struct PulseSimpleStream {
    api: Arc<PulseSimpleApi>,
    raw: *mut c_void,
}

// SAFETY: A `PulseSimpleStream` is owned and accessed by a single worker thread at a time.
unsafe impl Send for PulseSimpleStream {}

impl PulseSimpleStream {
    fn open_record(
        api: Arc<PulseSimpleApi>,
        app_name: &str,
        stream_name: &str,
        source_device: &str,
        channels: u8,
        frame_bytes: u32,
    ) -> Result<Self, String> {
        let app_c = CString::new(app_name).map_err(|e| e.to_string())?;
        let stream_c = CString::new(stream_name).map_err(|e| e.to_string())?;
        let dev_c = CString::new(source_device).map_err(|e| e.to_string())?;
        let spec = PaSampleSpec {
            format: PA_SAMPLE_S16LE,
            rate: u32::from(DEFAULT_AUDIO_SAMPLE_RATE_HZ),
            channels,
        };
        let attr = PaBufferAttr {
            maxlength: frame_bytes * 4,
            tlength: u32::MAX,
            prebuf: u32::MAX,
            minreq: u32::MAX,
            fragsize: frame_bytes,
        };
        let mut err: c_int = 0;
        // SAFETY: All pointers are valid NUL-terminated C strings or stack structs for the duration of `pa_simple_new`.
        let raw = unsafe {
            (api.pa_simple_new)(
                std::ptr::null(),
                app_c.as_ptr(),
                PA_STREAM_RECORD,
                dev_c.as_ptr(),
                stream_c.as_ptr(),
                &spec,
                std::ptr::null(),
                &attr,
                &mut err,
            )
        };
        if raw.is_null() {
            return Err(format!(
                "pa_simple_new(RECORD, {source_device}) failed: {}",
                api.strerror(err)
            ));
        }
        Ok(Self { api, raw })
    }

    fn open_playback(
        api: Arc<PulseSimpleApi>,
        app_name: &str,
        stream_name: &str,
        sink_device: &str,
        channels: u8,
        frame_bytes: u32,
    ) -> Result<Self, String> {
        let app_c = CString::new(app_name).map_err(|e| e.to_string())?;
        let stream_c = CString::new(stream_name).map_err(|e| e.to_string())?;
        let dev_c = CString::new(sink_device).map_err(|e| e.to_string())?;
        let spec = PaSampleSpec {
            format: PA_SAMPLE_S16LE,
            rate: u32::from(DEFAULT_AUDIO_SAMPLE_RATE_HZ),
            channels,
        };
        let attr = PaBufferAttr {
            maxlength: frame_bytes * 6,
            tlength: frame_bytes * 2,
            prebuf: frame_bytes,
            minreq: frame_bytes,
            fragsize: u32::MAX,
        };
        let mut err: c_int = 0;
        // SAFETY: All pointers are valid NUL-terminated C strings or stack structs for the duration of `pa_simple_new`.
        let raw = unsafe {
            (api.pa_simple_new)(
                std::ptr::null(),
                app_c.as_ptr(),
                PA_STREAM_PLAYBACK,
                dev_c.as_ptr(),
                stream_c.as_ptr(),
                &spec,
                std::ptr::null(),
                &attr,
                &mut err,
            )
        };
        if raw.is_null() {
            return Err(format!(
                "pa_simple_new(PLAYBACK, {sink_device}) failed: {}",
                api.strerror(err)
            ));
        }
        Ok(Self { api, raw })
    }

    fn read_exact(&mut self, buf: &mut [u8]) -> Result<(), String> {
        let mut err: c_int = 0;
        // SAFETY: `self.raw` is a valid open `pa_simple` record stream and `buf` is valid writable memory of `buf.len()` bytes.
        let rc = unsafe {
            (self.api.pa_simple_read)(
                self.raw,
                buf.as_mut_ptr().cast::<c_void>(),
                buf.len(),
                &mut err,
            )
        };
        if rc < 0 {
            Err(format!("pa_simple_read failed: {}", self.api.strerror(err)))
        } else {
            Ok(())
        }
    }

    fn write_all(&mut self, buf: &[u8]) -> Result<(), String> {
        let mut err: c_int = 0;
        // SAFETY: `self.raw` is a valid open `pa_simple` playback stream and `buf` is valid readable memory of `buf.len()` bytes.
        let rc = unsafe {
            (self.api.pa_simple_write)(self.raw, buf.as_ptr().cast::<c_void>(), buf.len(), &mut err)
        };
        if rc < 0 {
            Err(format!(
                "pa_simple_write failed: {}",
                self.api.strerror(err)
            ))
        } else {
            Ok(())
        }
    }

    fn flush(&mut self) {
        let mut err: c_int = 0;
        // SAFETY: `self.raw` is a valid open `pa_simple` stream.
        unsafe {
            let _ = (self.api.pa_simple_flush)(self.raw, &mut err);
        }
    }
}

impl Drop for PulseSimpleStream {
    fn drop(&mut self) {
        if !self.raw.is_null() {
            // SAFETY: `self.raw` was allocated by `pa_simple_new` and is freed exactly once on Drop.
            unsafe {
                (self.api.pa_simple_free)(self.raw);
            }
        }
    }
}

/// Receives a copy of the PCM the runtime moves, stamped on `CLOCK_MONOTONIC`
/// (the clock of the video frames). Used by the Streamers clip buffer
/// (RFC-0010). Called on the audio threads: implementations must not block.
pub trait AudioTap: Send + Sync {
    /// 5 ms of game audio captured from `snailXR (Audio)` (stereo PCM16 LE);
    /// `pts_ns` is the capture time of its first sample.
    fn game_audio(&self, pts_ns: u64, pcm_le: &[u8]);
    /// Headset microphone audio about to reach `snailXR (Microphone)` (mono
    /// PCM16 LE, gain applied); `pts_ns` is when it is played.
    fn mic_audio(&self, pts_ns: u64, pcm_le: &[u8]);
}

/// `CLOCK_MONOTONIC` in nanoseconds (0 if the clock fails).
fn monotonic_ns() -> u64 {
    let mut value = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `value` is a valid out-pointer and the clock id is valid.
    let result = unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut value) };
    if result != 0 || value.tv_sec < 0 || !(0..1_000_000_000).contains(&value.tv_nsec) {
        return 0;
    }
    (value.tv_sec as u64)
        .saturating_mul(1_000_000_000)
        .saturating_add(value.tv_nsec as u64)
}

/// Length of one downlink frame in nanoseconds (5 ms).
const DOWNLINK_FRAME_NS: u64 = 5_000_000;

struct SharedState {
    tap: Mutex<Option<Arc<dyn AudioTap>>>,
    audio_enabled: AtomicBool,
    audio_volume_percent: AtomicU32,
    mic_enabled: AtomicBool,
    mic_gain_percent: AtomicU32,
    session_connected: AtomicBool,
    stop: AtomicBool,
    captured_downlink_frames: AtomicU64,
    downlink_queue: Mutex<VecDeque<[u8; DOWNLINK_FRAME_BYTES]>>,
    uplink_jitter: Mutex<AudioJitterBuffer>,
}

/// Real-time Linux audio runtime managing `snailXR (Audio)` capture,
/// `snailXR (Microphone)` injection, and automatic default device routing.
pub struct LinuxAudioRuntime {
    devices: Mutex<LinuxVirtualAudioDevices>,
    auto_switch_on_session: bool,
    shared: Arc<SharedState>,
    capture_thread: Option<JoinHandle<()>>,
    mic_thread: Option<JoinHandle<()>>,
}

impl LinuxAudioRuntime {
    /// Creates the `snailXR (Audio)` and `snailXR (Microphone)` virtual drivers
    /// and starts the 5 ms capture and microphone injection threads.
    pub fn start(auto_switch_on_session: bool) -> Result<Self, String> {
        let devices = LinuxVirtualAudioDevices::create(false)?;
        let api = PulseSimpleApi::load()?;

        let record_stream = PulseSimpleStream::open_record(
            Arc::clone(&api),
            "SnailXR Server",
            "snailXR Downlink Capture",
            SNAILXR_AUDIO_MONITOR_SOURCE,
            DOWNLINK_CHANNELS,
            DOWNLINK_FRAME_BYTES as u32,
        )?;

        let mic_playback_stream = PulseSimpleStream::open_playback(
            Arc::clone(&api),
            "SnailXR Server",
            "snailXR Microphone Uplink",
            SNAILXR_MIC_BRIDGE_SINK_NAME,
            UPLINK_MIC_CHANNELS,
            UPLINK_MIC_FRAME_BYTES as u32,
        )?;

        let shared = Arc::new(SharedState {
            tap: Mutex::new(None),
            audio_enabled: AtomicBool::new(true),
            audio_volume_percent: AtomicU32::new(AUDIO_VOLUME_DEFAULT_PERCENT),
            mic_enabled: AtomicBool::new(true),
            mic_gain_percent: AtomicU32::new(MIC_GAIN_DEFAULT_PERCENT),
            session_connected: AtomicBool::new(false),
            stop: AtomicBool::new(false),
            captured_downlink_frames: AtomicU64::new(0),
            downlink_queue: Mutex::new(VecDeque::with_capacity(MAX_DOWNLINK_QUEUE_FRAMES)),
            uplink_jitter: Mutex::new(AudioJitterBuffer::new(
                UPLINK_MIC_CHANNELS,
                DEFAULT_TARGET_PREFILL_FRAMES,
            )),
        });

        let capture_api = Arc::clone(&api);
        let capture_shared = Arc::clone(&shared);
        let capture_thread = thread::Builder::new()
            .name("snail-audio-cap".to_string())
            .spawn(move || Self::capture_loop(capture_api, record_stream, capture_shared))
            .map_err(|err| format!("failed to spawn audio capture thread: {err}"))?;

        let mic_api = api;
        let mic_shared = Arc::clone(&shared);
        let mic_thread = match thread::Builder::new()
            .name("snail-mic-play".to_string())
            .spawn(move || Self::mic_playback_loop(mic_api, mic_playback_stream, mic_shared))
        {
            Ok(handle) => handle,
            Err(err) => {
                shared.stop.store(true, Ordering::Release);
                let mut devices = devices;
                devices.teardown_modules();
                let _ = capture_thread.join();
                return Err(format!("failed to spawn microphone playback thread: {err}"));
            }
        };

        Ok(Self {
            devices: Mutex::new(devices),
            auto_switch_on_session,
            shared,
            capture_thread: Some(capture_thread),
            mic_thread: Some(mic_thread),
        })
    }

    fn capture_loop(
        api: Arc<PulseSimpleApi>,
        stream: PulseSimpleStream,
        shared: Arc<SharedState>,
    ) {
        let mut stream = Some(stream);
        let mut frame = [0_u8; DOWNLINK_FRAME_BYTES];
        while !shared.stop.load(Ordering::Acquire) {
            if stream.is_none() {
                match PulseSimpleStream::open_record(
                    Arc::clone(&api),
                    "SnailXR Server",
                    "snailXR Downlink Capture",
                    SNAILXR_AUDIO_MONITOR_SOURCE,
                    DOWNLINK_CHANNELS,
                    DOWNLINK_FRAME_BYTES as u32,
                ) {
                    Ok(reopened) => stream = Some(reopened),
                    Err(_) => {
                        thread::sleep(Duration::from_millis(50));
                        continue;
                    }
                }
            }
            if stream.as_mut().unwrap().read_exact(&mut frame).is_err() {
                stream = None;
                if !shared.stop.load(Ordering::Acquire) {
                    thread::sleep(Duration::from_millis(50));
                }
                continue;
            }
            // The tap sees game audio whether or not the headset plays it.
            let tap = shared.tap.lock().ok().and_then(|tap| tap.clone());
            if let Some(tap) = tap {
                tap.game_audio(monotonic_ns().saturating_sub(DOWNLINK_FRAME_NS), &frame);
            }
            if !shared.session_connected.load(Ordering::Acquire)
                || !shared.audio_enabled.load(Ordering::Acquire)
            {
                continue;
            }
            // Downlink volume is applied once on the Quest playback endpoint so
            // full PCM16 headroom is preserved over UDP and volume sliders respond instantly.
            if let Ok(mut queue) = shared.downlink_queue.lock() {
                if queue.len() >= MAX_DOWNLINK_QUEUE_FRAMES {
                    queue.pop_front();
                }
                queue.push_back(frame);
            }
            shared
                .captured_downlink_frames
                .fetch_add(1, Ordering::Relaxed);
        }
    }

    fn mic_playback_loop(
        api: Arc<PulseSimpleApi>,
        stream: PulseSimpleStream,
        shared: Arc<SharedState>,
    ) {
        let mut stream = Some(stream);
        // Room for ±1 sample drift compensation (241 mono i16 samples = 482 bytes).
        let mut pcm_bytes = [0_u8; UPLINK_MIC_FRAME_BYTES + 4];

        while !shared.stop.load(Ordering::Acquire) {
            if stream.is_none() {
                match PulseSimpleStream::open_playback(
                    Arc::clone(&api),
                    "SnailXR Server",
                    "snailXR Microphone Uplink",
                    SNAILXR_MIC_BRIDGE_SINK_NAME,
                    UPLINK_MIC_CHANNELS,
                    UPLINK_MIC_FRAME_BYTES as u32,
                ) {
                    Ok(reopened) => stream = Some(reopened),
                    Err(_) => {
                        thread::sleep(Duration::from_millis(50));
                        continue;
                    }
                }
            }
            let active = shared.session_connected.load(Ordering::Acquire)
                && shared.mic_enabled.load(Ordering::Acquire);
            let n_bytes = if active {
                let written = if let Ok(mut jb) = shared.uplink_jitter.lock() {
                    jb.pop_frame_le_bytes(&mut pcm_bytes)
                } else {
                    pcm_bytes[..UPLINK_MIC_FRAME_BYTES].fill(0);
                    UPLINK_MIC_FRAME_BYTES
                };
                let gain = shared.mic_gain_percent.load(Ordering::Relaxed);
                apply_gain_le_bytes_in_place(&mut pcm_bytes[..written], gain);
                let tap = shared.tap.lock().ok().and_then(|tap| tap.clone());
                if let Some(tap) = tap {
                    tap.mic_audio(monotonic_ns(), &pcm_bytes[..written]);
                }
                written
            } else {
                pcm_bytes[..UPLINK_MIC_FRAME_BYTES].fill(0);
                UPLINK_MIC_FRAME_BYTES
            };

            // Let PipeWire/PulseAudio `pa_simple_write` pace the loop on its 48 kHz
            // audio clock so variable 239/240/241-sample drift adjustments take effect.
            if stream
                .as_mut()
                .unwrap()
                .write_all(&pcm_bytes[..n_bytes])
                .is_err()
            {
                stream = None;
                if !shared.stop.load(Ordering::Acquire) {
                    thread::sleep(Duration::from_millis(50));
                }
            }
        }
        if let Some(mut s) = stream {
            s.flush();
        }
    }

    /// Called when a Quest headset session connects. Automatically switches the
    /// Linux default sink to `snailXR (Audio)` and default source to
    /// `snailXR (Microphone)` when configured.
    pub fn on_session_connected(&self) {
        self.on_session_connected_with(true, true);
    }

    /// Called when a Quest headset session connects with explicit negotiated
    /// audio/microphone capabilities so non-audio sessions never hijack PC audio.
    pub fn on_session_connected_with(&self, audio_negotiated: bool, mic_negotiated: bool) {
        if let Ok(mut queue) = self.shared.downlink_queue.lock() {
            queue.clear();
        }
        if let Ok(mut jb) = self.shared.uplink_jitter.lock() {
            jb.reset();
        }
        let switch_sink =
            audio_negotiated && self.shared.audio_enabled.load(Ordering::Acquire);
        let switch_source =
            mic_negotiated && self.shared.mic_enabled.load(Ordering::Acquire);
        if self.auto_switch_on_session && (switch_sink || switch_source) {
            if let Ok(mut devices) = self.devices.lock() {
                if let Err(err) = devices.activate_default_routing_for(switch_sink, switch_source, true) {
                    eprintln!("warning: could not switch default audio devices to snailXR: {err}");
                }
            }
        }
        self.shared.session_connected.store(true, Ordering::Release);
    }

    /// Called when a Quest headset session disconnects. Restores the user's
    /// previous default audio sink and microphone source.
    pub fn on_session_disconnected(&self) {
        self.shared
            .session_connected
            .store(false, Ordering::Release);
        if let Ok(mut queue) = self.shared.downlink_queue.lock() {
            queue.clear();
        }
        if let Ok(mut jb) = self.shared.uplink_jitter.lock() {
            jb.reset();
        }
        if self.auto_switch_on_session {
            if let Ok(mut devices) = self.devices.lock() {
                devices.restore_default_routing();
            }
        }
    }

    /// Applies live audio and microphone settings without interrupting the stream.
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
            if let Ok(mut queue) = self.shared.downlink_queue.lock() {
                queue.clear();
            }
        }
        if prev_mic && !mic_enabled {
            if let Ok(mut jb) = self.shared.uplink_jitter.lock() {
                jb.reset();
            }
        }
    }

    /// Installs (or removes) the PCM tap of the Streamers clip buffer.
    pub fn set_tap(&self, tap: Option<Arc<dyn AudioTap>>) {
        if let Ok(mut slot) = self.shared.tap.lock() {
            *slot = tap;
        }
    }

    /// Returns whether PC-to-headset audio streaming is currently enabled.
    pub fn audio_enabled(&self) -> bool {
        self.shared.audio_enabled.load(Ordering::Relaxed)
    }

    /// Pops the oldest captured 5 ms stereo `PCM16` frame (`960 B`) ready for
    /// UDP downlink transmission to the headset.
    pub fn try_pop_downlink_frame(&self) -> Option<[u8; DOWNLINK_FRAME_BYTES]> {
        if !self.shared.audio_enabled.load(Ordering::Relaxed) {
            return None;
        }
        self.shared.downlink_queue.lock().ok()?.pop_front()
    }

    /// Pushes an incoming `UplinkMic` [`AudioPacket`] from the headset into the
    /// bounded jitter buffer feeding `snailXR (Microphone)`.
    pub fn push_uplink_mic_packet(&self, packet: &AudioPacket<'_>) {
        if !self.shared.mic_enabled.load(Ordering::Relaxed) {
            return;
        }
        if let Ok(mut jb) = self.shared.uplink_jitter.lock() {
            jb.push_packet(packet);
        }
    }

    /// Returns `(captured_downlink_frames, uplink_mic_jitter_stats)`.
    pub fn stats(&self) -> (u64, AudioBufferStats) {
        let captured = self.shared.captured_downlink_frames.load(Ordering::Relaxed);
        let mic_stats = self
            .shared
            .uplink_jitter
            .lock()
            .map(|jb| jb.stats())
            .unwrap_or_default();
        (captured, mic_stats)
    }

    /// Runs an end-to-end self-test of the Linux virtual audio drivers:
    /// creates `snailXR (Audio)` and `snailXR (Microphone)`, switches default
    /// routing, injects a 440 Hz test tone into both paths, verifies non-silent
    /// capture from both virtual devices, and restores the user's previous
    /// default sink and source.
    pub fn run_self_check() -> Result<LinuxAudioCheckReport, String> {
        let mut devices = LinuxVirtualAudioDevices::create(false)?;
        // Verify default sink/source switch & restore without relocating active desktop streams.
        devices.activate_default_routing_for(true, true, false)?;
        let (audio_sink, mic_source) = devices.verify_devices_present()?;
        let api = PulseSimpleApi::load()?;

        // 1. Test `snailXR (Audio)`: play 440 Hz stereo into `snailxr_audio` and
        //    record from `snailxr_audio.monitor`.
        let mut audio_play = PulseSimpleStream::open_playback(
            Arc::clone(&api),
            "SnailXR Audio Check",
            "440Hz Speaker Test",
            SNAILXR_AUDIO_SINK_NAME,
            DOWNLINK_CHANNELS,
            DOWNLINK_FRAME_BYTES as u32,
        )?;
        let mut audio_rec = PulseSimpleStream::open_record(
            Arc::clone(&api),
            "SnailXR Audio Check",
            "Speaker Monitor Capture",
            SNAILXR_AUDIO_MONITOR_SOURCE,
            DOWNLINK_CHANNELS,
            DOWNLINK_FRAME_BYTES as u32,
        )?;

        let mut sine = SineGenerator::new(440.0, 0.5);
        let mut stereo_buf = [0_u8; DOWNLINK_FRAME_BYTES];
        let mut captured_stereo =
            Vec::with_capacity((DEFAULT_AUDIO_FRAME_SAMPLES as usize) * 2 * 8);
        for _ in 0..12 {
            sine.fill_le_bytes(&mut stereo_buf, DOWNLINK_CHANNELS);
            audio_play.write_all(&stereo_buf)?;
            let mut rec_bytes = [0_u8; DOWNLINK_FRAME_BYTES];
            audio_rec.read_exact(&mut rec_bytes)?;
            let mut rec_samples = [0_i16; (DEFAULT_AUDIO_FRAME_SAMPLES as usize) * 2];
            decode_pcm16_le(&rec_bytes, &mut rec_samples);
            captured_stereo.extend_from_slice(&rec_samples);
        }
        let (audio_loopback_peak_dbfs, audio_loopback_rms_dbfs) =
            peak_and_rms_dbfs(&captured_stereo);

        // 2. Test `snailXR (Microphone)`: play 440 Hz mono into `snailxr_mic_bridge`
        //    and record from `snailxr_microphone`.
        let mut mic_play = PulseSimpleStream::open_playback(
            Arc::clone(&api),
            "SnailXR Audio Check",
            "440Hz Mic Uplink Test",
            SNAILXR_MIC_BRIDGE_SINK_NAME,
            UPLINK_MIC_CHANNELS,
            UPLINK_MIC_FRAME_BYTES as u32,
        )?;
        let mut mic_rec = PulseSimpleStream::open_record(
            api,
            "SnailXR Audio Check",
            "Virtual Mic Capture",
            SNAILXR_MIC_SOURCE_NAME,
            UPLINK_MIC_CHANNELS,
            UPLINK_MIC_FRAME_BYTES as u32,
        )?;

        let mut mono_buf = [0_u8; UPLINK_MIC_FRAME_BYTES];
        let mut captured_mono = Vec::with_capacity((DEFAULT_AUDIO_FRAME_SAMPLES as usize) * 8);
        for _ in 0..12 {
            sine.fill_le_bytes(&mut mono_buf, UPLINK_MIC_CHANNELS);
            mic_play.write_all(&mono_buf)?;
            let mut rec_bytes = [0_u8; UPLINK_MIC_FRAME_BYTES];
            mic_rec.read_exact(&mut rec_bytes)?;
            let mut rec_samples = [0_i16; DEFAULT_AUDIO_FRAME_SAMPLES as usize];
            decode_pcm16_le(&rec_bytes, &mut rec_samples);
            captured_mono.extend_from_slice(&rec_samples);
        }
        let (mic_loopback_peak_dbfs, mic_loopback_rms_dbfs) = peak_and_rms_dbfs(&captured_mono);

        devices.restore_default_routing();
        let (restored_default_sink, restored_default_source) = devices.previous_defaults();

        if audio_loopback_peak_dbfs <= -20.0 {
            return Err(format!(
                "snailXR (Audio) loopback appears silent (peak={audio_loopback_peak_dbfs:.2} dBFS)"
            ));
        }
        if mic_loopback_peak_dbfs <= -20.0 {
            return Err(format!(
                "snailXR (Microphone) loopback appears silent (peak={mic_loopback_peak_dbfs:.2} dBFS)"
            ));
        }

        Ok(LinuxAudioCheckReport {
            audio_sink,
            mic_source,
            restored_default_sink,
            restored_default_source,
            audio_loopback_peak_dbfs,
            audio_loopback_rms_dbfs,
            mic_loopback_peak_dbfs,
            mic_loopback_rms_dbfs,
        })
    }
}

impl Drop for LinuxAudioRuntime {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Release);
        self.shared
            .session_connected
            .store(false, Ordering::Release);
        // Tear down virtual modules BEFORE joining worker threads so PipeWire/PulseAudio
        // immediately unblocks any pending `pa_simple_read` on `snailxr_audio.monitor`.
        if let Ok(mut devices) = self.devices.lock() {
            devices.teardown_modules();
        }
        if let Some(handle) = self.capture_thread.take() {
            let _ = handle.join();
        }
        if let Some(handle) = self.mic_thread.take() {
            let _ = handle.join();
        }
    }
}
