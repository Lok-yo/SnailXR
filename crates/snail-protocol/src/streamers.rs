//! v0.12 «Streamers» wire types and setting ranges (`STREAMERS_V1`, RFC-0010):
//! the server-side clip replay buffer and the OBS-only mirror.
//!
//! Both features are off by default. The headset only controls them: the
//! replay buffer, the clip files and the mirror socket all live on the PC.

use crate::settings::SettingRange;

/// Clip window options in seconds ([`crate::SettingId::CLIP_SECONDS`] is an
/// index into this list). The hard limit is five minutes.
pub const CLIP_SECONDS_OPTIONS: [u32; 11] = [10, 15, 20, 30, 45, 60, 90, 120, 180, 240, 300];

/// Index of the recommended and default clip window (30 s).
pub const CLIP_SECONDS_DEFAULT_INDEX: u8 = 3;

/// Longest clip window in seconds.
pub const MAX_CLIP_SECONDS: u32 = 300;

/// Advertised range of [`crate::SettingId::CLIP_SECONDS`].
pub const CLIP_SECONDS_RANGE: SettingRange = SettingRange::Enum {
    options: CLIP_SECONDS_OPTIONS.len() as u8,
};

/// Clip quality presets ([`crate::SettingId::CLIP_QUALITY`]).
#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
#[repr(u8)]
pub enum ClipQuality {
    /// 12 Mbps at 1080p60.
    Normal = 0,
    /// 20 Mbps at 1080p60 (default).
    #[default]
    High = 1,
    /// 35 Mbps at 1080p60.
    Maximum = 2,
}

impl ClipQuality {
    /// Every preset in wire order.
    pub const ALL: [Self; 3] = [Self::Normal, Self::High, Self::Maximum];

    /// Preset of an option index.
    pub const fn from_index(index: u8) -> Option<Self> {
        match index {
            0 => Some(Self::Normal),
            1 => Some(Self::High),
            2 => Some(Self::Maximum),
            _ => None,
        }
    }

    /// Target bitrate in kbps for an output of `width`×`height` at `fps`,
    /// scaled from the 1080p60 reference by pixel rate (at least half the
    /// preset reference, i.e. ≥ 6 Mbps for Normal, capped at 80 Mbps).
    pub fn bitrate_kbps(self, width: u32, height: u32, fps: u32) -> u32 {
        let reference: u128 = match self {
            Self::Normal => 12_000,
            Self::High => 20_000,
            Self::Maximum => 35_000,
        };
        let rate = u128::from(width) * u128::from(height) * u128::from(fps.max(1));
        let reference_rate = 1_920_u128 * 1_080 * 60;
        // Bitrate grows slower than pixel rate: half of the reference is
        // fixed and half follows the pixel rate.
        let scaled = reference * (rate + reference_rate) / (2 * reference_rate);
        scaled.clamp(4_000, 80_000) as u32
    }
}

/// Advertised range of [`crate::SettingId::CLIP_QUALITY`].
pub const CLIP_QUALITY_RANGE: SettingRange = SettingRange::Enum {
    options: ClipQuality::ALL.len() as u8,
};

/// Output heights of the spectator view
/// ([`crate::SettingId::SPECTATOR_RESOLUTION`] is an index into this list).
pub const SPECTATOR_HEIGHTS: [u32; 3] = [720, 1_080, 1_440];

/// Index of the default spectator height (1080p).
pub const SPECTATOR_RESOLUTION_DEFAULT_INDEX: u8 = 1;

/// Advertised range of [`crate::SettingId::SPECTATOR_RESOLUTION`].
pub const SPECTATOR_RESOLUTION_RANGE: SettingRange = SettingRange::Enum {
    options: SPECTATOR_HEIGHTS.len() as u8,
};

/// Framing of the spectator view ([`crate::SettingId::SPECTATOR_VIEW`]).
#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
#[repr(u8)]
pub enum SpectatorView {
    /// 16:9 crop centred on the eye's optical axis (default).
    #[default]
    Wide = 0,
    /// The whole eye, square.
    FullEye = 1,
}

impl SpectatorView {
    /// Every view in wire order.
    pub const ALL: [Self; 2] = [Self::Wide, Self::FullEye];

    /// View of an option index.
    pub const fn from_index(index: u8) -> Option<Self> {
        match index {
            0 => Some(Self::Wide),
            1 => Some(Self::FullEye),
            _ => None,
        }
    }

    /// Output size for an output `height` (width rounded to even pixels).
    pub const fn size(self, height: u32) -> (u32, u32) {
        match self {
            Self::Wide => {
                let w = ((height as u64) * 16 / 9 + 1) & !1;
                let clamped = if w > (u32::MAX as u64 - 1) {
                    !1
                } else {
                    w as u32
                };
                (clamped, height)
            }
            Self::FullEye => (height.saturating_add(1) & !1, height),
        }
    }
}

/// Advertised range of [`crate::SettingId::SPECTATOR_VIEW`].
pub const SPECTATOR_VIEW_RANGE: SettingRange = SettingRange::Enum {
    options: SpectatorView::ALL.len() as u8,
};

/// Video codec of saved clips ([`crate::SettingId::CLIP_CODEC`]).
#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
#[repr(u8)]
pub enum ClipCodec {
    /// H.264 / AVC High (default, plays everywhere).
    #[default]
    H264 = 0,
    /// H.265 / HEVC Main (higher quality per bit than H.264).
    Hevc = 1,
    /// AV1 Main (highest compression efficiency; needs an AV1 hardware encoder).
    Av1 = 2,
}

impl ClipCodec {
    /// Every codec in wire order.
    pub const ALL: [Self; 3] = [Self::H264, Self::Hevc, Self::Av1];

    /// Codec of an option index.
    pub const fn from_index(index: u8) -> Option<Self> {
        match index {
            0 => Some(Self::H264),
            1 => Some(Self::Hevc),
            2 => Some(Self::Av1),
            _ => None,
        }
    }

    /// Bit of this codec in [`StreamersStatus::codecs`](crate::StreamersStatus::codecs).
    pub const fn bit(self) -> u8 {
        1 << (self as u8)
    }
}

/// Advertised range of [`crate::SettingId::CLIP_CODEC`].
pub const CLIP_CODEC_RANGE: SettingRange = SettingRange::Enum {
    options: ClipCodec::ALL.len() as u8,
};

/// Bits of [`ClipCodec`] values a status may report.
pub const KNOWN_CLIP_CODEC_BITS: u8 = (1 << ClipCodec::ALL.len()) - 1;

/// What a [`crate::ClipCommand`] asks for.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
#[repr(u8)]
pub enum ClipAction {
    /// Write the current replay buffer to a clip file.
    Save = 1,
    /// Ask for an immediate [`crate::StreamersStatus`] report.
    Status = 2,
}

impl ClipAction {
    pub(crate) const fn from_wire(value: u8) -> Option<Self> {
        match value {
            1 => Some(Self::Save),
            2 => Some(Self::Status),
            _ => None,
        }
    }
}

/// Why a [`crate::StreamersStatus`] was sent.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
#[repr(u8)]
pub enum ClipResult {
    /// Periodic or requested report; nothing was saved.
    Report = 0,
    /// The clip was written (`last_clip_ms` is its length).
    Saved = 1,
    /// Writing the clip failed (see the server log).
    Failed = 2,
    /// The buffer holds no complete keyframe interval yet.
    Empty = 3,
    /// Clips are disabled.
    Disabled = 4,
    /// Two clips are already being written.
    Busy = 5,
    /// The save was accepted and is being written; `Saved` or `Failed` with
    /// the same sequence follows.
    Accepted = 6,
}

impl ClipResult {
    pub(crate) const fn from_wire(value: u8) -> Option<Self> {
        match value {
            0 => Some(Self::Report),
            1 => Some(Self::Saved),
            2 => Some(Self::Failed),
            3 => Some(Self::Empty),
            4 => Some(Self::Disabled),
            5 => Some(Self::Busy),
            6 => Some(Self::Accepted),
            _ => None,
        }
    }
}

/// State bits of a [`crate::StreamersStatus`].
#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
#[repr(transparent)]
pub struct StreamersFlags(u8);

impl StreamersFlags {
    /// No bit set.
    pub const NONE: Self = Self(0);
    /// The replay buffer is recording.
    pub const RECORDING: Self = Self(1 << 0);
    /// The mirror socket is listening for OBS.
    pub const MIRROR_LISTENING: Self = Self(1 << 1);
    /// OBS is connected to the mirror.
    pub const OBS_CONNECTED: Self = Self(1 << 2);
    /// The spectator is paused (desktop mode or no game frames).
    pub const PAUSED: Self = Self(1 << 3);
    /// A clip is being written.
    pub const SAVING: Self = Self(1 << 4);

    pub(crate) const KNOWN_BITS: u8 = (1 << 5) - 1;

    /// Flags from raw bits (both the encoder and decoder reject unknown bits).
    pub const fn from_bits(bits: u8) -> Self {
        Self(bits)
    }

    /// Raw bits.
    pub const fn bits(self) -> u8 {
        self.0
    }

    /// Whether every bit of `other` is set.
    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    /// Union of two sets.
    #[must_use]
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clip_window_default_is_thirty_seconds_and_limit_five_minutes() {
        assert_eq!(
            CLIP_SECONDS_OPTIONS[usize::from(CLIP_SECONDS_DEFAULT_INDEX)],
            30
        );
        assert_eq!(*CLIP_SECONDS_OPTIONS.last().unwrap(), MAX_CLIP_SECONDS);
        assert!(CLIP_SECONDS_OPTIONS.windows(2).all(|w| w[0] < w[1]));
    }

    #[test]
    fn quality_bitrates_match_the_1080p60_reference() {
        assert_eq!(ClipQuality::Normal.bitrate_kbps(1920, 1080, 60), 12_000);
        assert_eq!(ClipQuality::High.bitrate_kbps(1920, 1080, 60), 20_000);
        assert_eq!(ClipQuality::Maximum.bitrate_kbps(1920, 1080, 60), 35_000);
        assert!(ClipQuality::High.bitrate_kbps(1280, 720, 60) < 20_000);
        assert!(ClipQuality::High.bitrate_kbps(2560, 1440, 60) > 20_000);
        let tiny = ClipQuality::Normal.bitrate_kbps(16, 16, 1);
        assert!((4_000..12_000).contains(&tiny));
    }

    #[test]
    fn spectator_sizes_are_even() {
        for height in SPECTATOR_HEIGHTS {
            let (w, h) = SpectatorView::Wide.size(height);
            assert_eq!(w % 2, 0);
            assert_eq!(h, height);
            assert_eq!(SpectatorView::FullEye.size(height), (height, height));
        }
        assert_eq!(SpectatorView::Wide.size(1080), (1920, 1080));
        assert_eq!(SpectatorView::Wide.size(720), (1280, 720));
        assert_eq!(SpectatorView::Wide.size(1440), (2560, 1440));
    }

    #[test]
    fn codec_bits() {
        assert_eq!(ClipCodec::H264.bit(), 1);
        assert_eq!(ClipCodec::Hevc.bit(), 2);
        assert_eq!(ClipCodec::Av1.bit(), 4);
        assert_eq!(KNOWN_CLIP_CODEC_BITS, 7);
        for (i, codec) in ClipCodec::ALL.iter().enumerate() {
            assert_eq!(ClipCodec::from_index(i as u8), Some(*codec));
        }
        assert_eq!(ClipCodec::from_index(3), None);
    }
}
