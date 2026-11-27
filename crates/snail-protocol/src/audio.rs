//! Audio wire types and setting ranges for v0.9 (RFC-0008, `AUDIO_V1` / `MIC_V1`).

use crate::settings::SettingRange;

/// Default PCM sample rate in Hz for v0.9 audio and microphone streams.
pub const DEFAULT_AUDIO_SAMPLE_RATE_HZ: u16 = 48_000;

/// Default samples per channel in one 5 ms `AudioPacket` at 48 kHz.
pub const DEFAULT_AUDIO_FRAME_SAMPLES: u16 = 240;

/// Minimum samples per channel in one `AudioPacket` (1 ms at 48 kHz).
pub const MIN_AUDIO_FRAME_SAMPLES: u16 = 48;

/// Maximum samples per channel in one `AudioPacket` (`340 * 2 ch * 2 B = 1,360 B`,
/// keeping the complete datagram at `1,408 B <= LAN_DATAGRAM_BYTES`).
pub const MAX_AUDIO_FRAME_SAMPLES: u16 = 340;

/// Default playback volume in percent (`SettingId::AUDIO_VOLUME_PERCENT`).
pub const AUDIO_VOLUME_DEFAULT_PERCENT: u32 = 100;

/// Default microphone gain in percent (`SettingId::MIC_GAIN_PERCENT`).
pub const MIC_GAIN_DEFAULT_PERCENT: u32 = 100;

/// Advertised range for [`crate::SettingId::AUDIO_VOLUME_PERCENT`] (`0..=150%`, step `5%`).
pub const AUDIO_VOLUME_RANGE: SettingRange = SettingRange::U32 {
    minimum: 0,
    maximum: 150,
    step: 5,
};

/// Advertised range for [`crate::SettingId::MIC_GAIN_PERCENT`] (`0..=200%`, step `5%`).
pub const MIC_GAIN_RANGE: SettingRange = SettingRange::U32 {
    minimum: 0,
    maximum: 200,
    step: 5,
};

/// Direction of an [`crate::AudioPacket`].
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
#[repr(u8)]
pub enum AudioDirection {
    /// PC server (`snailXR (Audio)`) → Quest headset speakers (`AUDIO_V1`).
    Downlink = 0,
    /// Quest headset microphone → PC server (`snailXR (Microphone)`, `MIC_V1`).
    UplinkMic = 1,
}

impl AudioDirection {
    pub(crate) const fn from_wire(value: u8) -> Option<Self> {
        match value {
            0 => Some(Self::Downlink),
            1 => Some(Self::UplinkMic),
            _ => None,
        }
    }
}

/// Wire audio sample format of an [`crate::AudioPacket`].
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
#[repr(u8)]
pub enum AudioCodecId {
    /// Interleaved 16-bit signed little-endian PCM (`S16LE`).
    PcmS16Le = 1,
}

impl AudioCodecId {
    pub(crate) const fn from_wire(value: u8) -> Option<Self> {
        match value {
            1 => Some(Self::PcmS16Le),
            _ => None,
        }
    }

    /// Bytes per single-channel sample for this PCM codec.
    pub const fn bytes_per_sample(self) -> usize {
        match self {
            Self::PcmS16Le => 2,
        }
    }
}

/// Exact payload byte length for a validated `(codec, channels, frame_samples)` tuple,
/// or `None` if any parameter is out of the v0.9 range.
pub const fn audio_payload_len_checked(
    codec: AudioCodecId,
    channels: u8,
    frame_samples: u16,
) -> Option<usize> {
    if !matches!(channels, 1 | 2) {
        return None;
    }
    if frame_samples < MIN_AUDIO_FRAME_SAMPLES || frame_samples > MAX_AUDIO_FRAME_SAMPLES {
        return None;
    }
    Some((frame_samples as usize) * (channels as usize) * codec.bytes_per_sample())
}
