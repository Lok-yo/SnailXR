#![doc = include_str!("../README.md")]

pub mod android;
pub mod dsp;
pub mod jitter;
#[cfg(target_os = "linux")]
pub mod linux;

pub use android::QuestAudioRuntime;
pub use dsp::{
    apply_gain_le_bytes_in_place, apply_gain_pcm16_in_place, decode_pcm16_le, encode_pcm16_le,
    mono_to_stereo_pcm16, peak_and_rms_dbfs, stereo_to_mono_pcm16, SineGenerator,
    DOWNLINK_CHANNELS, DOWNLINK_FRAME_BYTES, DOWNLINK_FRAME_SAMPLES_TOTAL, UPLINK_MIC_CHANNELS,
    UPLINK_MIC_FRAME_BYTES, UPLINK_MIC_FRAME_SAMPLES_TOTAL,
};
pub use jitter::{
    AudioBufferStats, AudioJitterBuffer, DEFAULT_TARGET_PREFILL_FRAMES, HIGH_WATERMARK_FRAMES,
    JITTER_SLOTS, LOW_WATERMARK_FRAMES,
};
#[cfg(target_os = "linux")]
pub use linux::{
    install_shutdown_signal_handlers, shutdown_signaled, AudioTap, LinuxAudioCheckReport,
    LinuxAudioRuntime, LinuxVirtualAudioDevices, SNAILXR_AUDIO_DESCRIPTION,
    SNAILXR_AUDIO_MONITOR_SOURCE, SNAILXR_AUDIO_SINK_NAME, SNAILXR_MIC_BRIDGE_SINK_NAME,
    SNAILXR_MIC_DESCRIPTION, SNAILXR_MIC_SOURCE_NAME,
};
