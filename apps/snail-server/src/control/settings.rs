//! Server settings model: stable keys, typed values, ranges and snapshots.
//!
//! Keys are numbered once and never reused (RFC-0006). The same numbers go on
//! the wire in v0.7 (`SettingsSnapshot` / `SettingsUpdate`), so a key that is
//! retired keeps its number reserved.

use snail_gpu::ResampleQuality;

use crate::ssw_send::{
    SswMode, SSW_BUDGET_KBPS_DEFAULT, SSW_BUDGET_KBPS_MAX, SSW_BUDGET_KBPS_MIN,
    SSW_BUDGET_KBPS_STEP,
};

/// One server setting. The discriminant is the stable wire id.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
#[repr(u16)]
pub enum SettingKey {
    /// Target encoder bitrate in kbit/s (the ceiling ABR steps down from).
    BitrateKbps = 1,
    /// Manual render scale in percent, inside the Auto-DRS bounds.
    RenderScalePercent = 2,
    /// Encoded width of one eye in pixels.
    EyeWidth = 3,
    /// Encoded height of one eye in pixels.
    EyeHeight = 4,
    /// Stream refresh rate in Hz.
    RefreshHz = 5,
    /// Preferred video codec.
    Codec = 6,
    /// Adaptive bitrate on/off.
    Abr = 7,
    /// Automatic render scale (Auto-DRS) on/off.
    AutoDrs = 8,
    /// Lowest render scale Auto-DRS may pick, in percent.
    DrsMinPercent = 9,
    /// Highest render scale Auto-DRS may pick, in percent.
    DrsMaxPercent = 10,
    /// Resampling filter applied before encoding.
    Resample = 11,
    // 12 FEC mode, 13 capture FPS and 14 desktop source are reserved by
    // RFC-0006 and arrive with the PRs that implement them.
    /// Synchronous spacewarp mode (RFC-0007). Listed only to SSW_V1 sessions.
    SswMode = 15,
    /// Motion-field bitrate budget in kbps (RFC-0007).
    SswMotionBudgetKbps = 16,
    /// Where motion is estimated: PC (headset is reserved for PR-12).
    SswEstimator = 17,
    /// PC-to-headset audio downlink on/off (RFC-0008). Listed only to AUDIO_V1 sessions.
    AudioEnabled = 18,
    /// PC-to-headset audio playback volume in percent (RFC-0008).
    AudioVolumePercent = 19,
    /// Headset-to-PC microphone uplink on/off (RFC-0008). Listed only to MIC_V1 sessions.
    MicEnabled = 20,
    /// Headset-to-PC microphone uplink gain in percent (RFC-0008).
    MicGainPercent = 21,
    /// Encoded size of the desktop video (native or a lower height). Listed
    /// only to DESKTOP_LAYER_V1 sessions.
    DesktopResolution = 22,
    /// Bitrate of the desktop video in kbit/s.
    DesktopBitrateKbps = 23,
    // 24–28 are left for the estimated body trackers (`BODY_V1`).
    /// Clip replay buffer on/off (RFC-0010). Listed only to STREAMERS_V1 sessions.
    ClipsEnabled = 29,
    /// Clip window (index into `snail_protocol::CLIP_SECONDS_OPTIONS`).
    ClipSeconds = 30,
    /// Clip quality preset.
    ClipQuality = 31,
    /// Headset microphone as a second clip audio track.
    ClipMic = 32,
    /// OBS mirror socket on/off.
    MirrorEnabled = 33,
    /// Spectator output height.
    SpectatorResolution = 34,
    /// Spectator framing (16:9 or full eye).
    SpectatorView = 35,
    /// Clip video codec.
    ClipCodec = 36,
    /// Hold controllers the headset loses sight of instead of letting the game
    /// extrapolate them (MB-4). No capability bit.
    ControllerSafeguards = 37,
}

impl SettingKey {
    /// Every key this server implements, in snapshot order.
    pub const ALL: [Self; 29] = [
        Self::BitrateKbps,
        Self::RenderScalePercent,
        Self::EyeWidth,
        Self::EyeHeight,
        Self::RefreshHz,
        Self::Codec,
        Self::Abr,
        Self::AutoDrs,
        Self::DrsMinPercent,
        Self::DrsMaxPercent,
        Self::Resample,
        Self::SswMode,
        Self::SswMotionBudgetKbps,
        Self::SswEstimator,
        Self::AudioEnabled,
        Self::AudioVolumePercent,
        Self::MicEnabled,
        Self::MicGainPercent,
        Self::DesktopResolution,
        Self::DesktopBitrateKbps,
        Self::ClipsEnabled,
        Self::ClipSeconds,
        Self::ClipQuality,
        Self::ClipMic,
        Self::MirrorEnabled,
        Self::SpectatorResolution,
        Self::SpectatorView,
        Self::ClipCodec,
        Self::ControllerSafeguards,
    ];

    /// Stable wire id.
    pub const fn id(self) -> u16 {
        self as u16
    }

    /// The key with wire id `id`, or `None` for ids this server does not know
    /// (reported as `Unsupported`, never an error).
    pub fn from_id(id: u16) -> Option<Self> {
        Self::ALL.into_iter().find(|key| key.id() == id)
    }

    /// Name used in `server.conf` and in the stdin `settings` listing.
    pub const fn name(self) -> &'static str {
        match self {
            Self::BitrateKbps => "bitrate_mbps",
            Self::RenderScalePercent => "render_scale",
            Self::EyeWidth => "eye_width",
            Self::EyeHeight => "eye_height",
            Self::RefreshHz => "refresh_hz",
            Self::Codec => "codec",
            Self::Abr => "abr",
            Self::AutoDrs => "auto_drs",
            Self::DrsMinPercent => "drs_min_scale",
            Self::DrsMaxPercent => "drs_max_scale",
            Self::Resample => "resample",
            Self::SswMode => "ssw_mode",
            Self::SswMotionBudgetKbps => "ssw_budget_kbps",
            Self::SswEstimator => "ssw_estimator",
            Self::AudioEnabled => "audio",
            Self::AudioVolumePercent => "audio_volume",
            Self::MicEnabled => "mic",
            Self::MicGainPercent => "mic_gain",
            Self::DesktopResolution => "desktop_resolution",
            Self::DesktopBitrateKbps => "desktop_bitrate_mbps",
            Self::ClipsEnabled => "clips",
            Self::ClipSeconds => "clip_seconds",
            Self::ClipQuality => "clip_quality",
            Self::ClipMic => "clip_mic",
            Self::MirrorEnabled => "mirror",
            Self::SpectatorResolution => "spectator_resolution",
            Self::SpectatorView => "spectator_view",
            Self::ClipCodec => "clip_codec",
            Self::ControllerSafeguards => "controller_safeguards",
        }
    }

    /// The key named `name` in `server.conf`.
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|key| key.name() == name)
    }

    /// How a change to this key takes effect.
    pub const fn apply_class(self) -> ApplyClass {
        match self {
            Self::BitrateKbps
            | Self::RenderScalePercent
            | Self::Abr
            | Self::AutoDrs
            | Self::DrsMinPercent
            | Self::DrsMaxPercent
            | Self::Resample
            | Self::SswMode
            | Self::SswMotionBudgetKbps
            | Self::SswEstimator
            | Self::AudioEnabled
            | Self::AudioVolumePercent
            | Self::MicEnabled
            | Self::MicGainPercent
            | Self::DesktopResolution
            | Self::DesktopBitrateKbps
            | Self::ClipsEnabled
            | Self::ClipSeconds
            | Self::ClipQuality
            | Self::ClipMic
            | Self::MirrorEnabled
            | Self::SpectatorResolution
            | Self::SpectatorView
            | Self::ClipCodec
            | Self::ControllerSafeguards => ApplyClass::Live,
            Self::EyeWidth | Self::EyeHeight | Self::RefreshHz => ApplyClass::RestartsStream,
            Self::Codec => ApplyClass::NextLaunch,
        }
    }
}

/// How a setting change takes effect.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ApplyClass {
    /// Immediately, without interrupting the stream.
    Live,
    /// Immediately, with a new `StreamStart` and one IDR.
    RestartsStream,
    /// Stored (and saved by `save`), used the next time the server starts.
    NextLaunch,
}

/// A typed setting value.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SettingValue {
    Bool(bool),
    U32(u32),
    /// Index into [`SettingRange::Choice::options`].
    Choice(u8),
}

/// Valid values of one setting.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SettingRange {
    Bool,
    /// Inclusive bounds. `step` is a hint for sliders; any value inside the
    /// bounds is accepted.
    U32 {
        min: u32,
        max: u32,
        step: u32,
    },
    /// Option names, indexed by [`SettingValue::Choice`].
    Choice {
        options: &'static [&'static str],
    },
}

impl SettingRange {
    pub fn check(self, value: SettingValue) -> Result<(), RejectReason> {
        match (self, value) {
            (Self::Bool, SettingValue::Bool(_)) => Ok(()),
            (Self::U32 { min, max, .. }, SettingValue::U32(value)) => {
                if (min..=max).contains(&value) {
                    Ok(())
                } else {
                    Err(RejectReason::OutOfRange)
                }
            }
            (Self::Choice { options }, SettingValue::Choice(index)) => {
                if usize::from(index) < options.len() {
                    Ok(())
                } else {
                    Err(RejectReason::OutOfRange)
                }
            }
            _ => Err(RejectReason::WrongKind),
        }
    }
}

/// Why a setting change was not applied.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RejectReason {
    /// The value kind does not match the key (e.g. a bool for the bitrate).
    WrongKind,
    /// Outside the advertised range.
    OutOfRange,
    /// Inconsistent with another setting (Auto-DRS minimum above maximum).
    Conflict,
    /// The stream pipeline refused it (details in the operator log).
    Failed,
}

impl RejectReason {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::WrongKind => "wrong value type",
            Self::OutOfRange => "out of range",
            Self::Conflict => "conflicts with another setting",
            Self::Failed => "the stream rejected it",
        }
    }
}

/// One requested change.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SettingChange {
    pub key: SettingKey,
    pub value: SettingValue,
}

impl SettingChange {
    pub const fn new(key: SettingKey, value: SettingValue) -> Self {
        Self { key, value }
    }
}

/// One entry of a [`SettingsSnapshot`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SettingEntry {
    pub key: SettingKey,
    pub value: SettingValue,
    pub range: SettingRange,
    pub apply: ApplyClass,
}

/// Every setting with its current value and valid range. `revision` grows
/// by one each time a change is applied; a client edits on top of a revision.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SettingsSnapshot {
    pub revision: u32,
    pub entries: Vec<SettingEntry>,
}

impl SettingsSnapshot {
    pub fn get(&self, key: SettingKey) -> Option<&SettingEntry> {
        self.entries.iter().find(|entry| entry.key == key)
    }
}

/// Codec the server prefers when the Quest supports it.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum CodecPreference {
    /// HEVC when VA-API supports it, otherwise H.264.
    #[default]
    Auto,
    Avc,
    Hevc,
}

impl CodecPreference {
    pub const OPTIONS: &'static [&'static str] = &["auto", "avc", "hevc"];

    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "auto" => Some(Self::Auto),
            "avc" | "h264" => Some(Self::Avc),
            "hevc" | "h265" => Some(Self::Hevc),
            _ => None,
        }
    }

    pub const fn name(self) -> &'static str {
        Self::OPTIONS[self.index() as usize]
    }

    const fn index(self) -> u8 {
        match self {
            Self::Auto => 0,
            Self::Avc => 1,
            Self::Hevc => 2,
        }
    }

    const fn from_index(index: u8) -> Option<Self> {
        match index {
            0 => Some(Self::Auto),
            1 => Some(Self::Avc),
            2 => Some(Self::Hevc),
            _ => None,
        }
    }
}

/// Setting 17 choices, in wire order.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum SswEstimator {
    /// On the PC GPU (`snail_gpu::GpuMotionEstimator`).
    #[default]
    Pc,
    /// On the headset: reserved for PR-12, rejected for now.
    Headset,
}

impl SswEstimator {
    pub const OPTIONS: &'static [&'static str] = &["pc", "headset"];

    pub const fn index(self) -> u8 {
        match self {
            Self::Pc => 0,
            Self::Headset => 1,
        }
    }

    pub const fn from_index(index: u8) -> Option<Self> {
        match index {
            0 => Some(Self::Pc),
            1 => Some(Self::Headset),
            _ => None,
        }
    }

    pub const fn name(self) -> &'static str {
        Self::OPTIONS[self.index() as usize]
    }
}

/// Setting 22 choices, in wire order (heights from
/// `snail_protocol::DESKTOP_RESOLUTION_HEIGHTS`).
pub const DESKTOP_RESOLUTION_OPTIONS: &[&str] = &["native", "900p", "720p", "540p"];

/// Output height of desktop resolution choice `index`; `None` keeps the
/// monitor's own size.
pub fn desktop_resolution_height(index: u8) -> Option<u32> {
    snail_protocol::DESKTOP_RESOLUTION_HEIGHTS
        .get(usize::from(index))
        .copied()
        .flatten()
}

/// Setting 30 choices: the clip window in seconds.
pub const CLIP_SECONDS_NAMES: &[&str] = &[
    "10", "15", "20", "30", "45", "60", "90", "120", "180", "240", "300",
];
/// Setting 31 choices, in wire order.
pub const CLIP_QUALITY_OPTIONS: &[&str] = &["normal", "high", "max"];
/// Setting 34 choices, in wire order.
pub const SPECTATOR_RESOLUTION_OPTIONS: &[&str] = &["720p", "1080p", "1440p"];
/// Setting 35 choices, in wire order.
pub const SPECTATOR_VIEW_OPTIONS: &[&str] = &["16:9", "eye"];
/// Setting 36 choices, in wire order.
pub const CLIP_CODEC_OPTIONS: &[&str] = &["h264", "hevc", "av1"];

/// Resampling choices, in wire order.
pub const RESAMPLE_OPTIONS: &[&str] = &["lanczos", "bilinear-cas", "bilinear", "sgsr"];

/// Parses a `--resample` / `resample` / `server.conf` filter name.
pub fn parse_resample(text: &str) -> Option<ResampleQuality> {
    match text {
        "lanczos" | "lanczos2" | "lanczos-cas" => Some(ResampleQuality::Lanczos2Cas),
        "bilinear-cas" => Some(ResampleQuality::BilinearCas),
        "bilinear" => Some(ResampleQuality::Bilinear),
        "sgsr" => Some(ResampleQuality::Sgsr),
        _ => None,
    }
}

const fn resample_index(quality: ResampleQuality) -> u8 {
    match quality {
        ResampleQuality::Lanczos2Cas => 0,
        ResampleQuality::BilinearCas => 1,
        ResampleQuality::Bilinear => 2,
        ResampleQuality::Sgsr => 3,
    }
}

const fn resample_from_index(index: u8) -> Option<ResampleQuality> {
    match index {
        0 => Some(ResampleQuality::Lanczos2Cas),
        1 => Some(ResampleQuality::BilinearCas),
        2 => Some(ResampleQuality::Bilinear),
        3 => Some(ResampleQuality::Sgsr),
        _ => None,
    }
}

/// Name of a resampling filter as accepted by [`parse_resample`].
pub const fn resample_name(quality: ResampleQuality) -> &'static str {
    RESAMPLE_OPTIONS[resample_index(quality) as usize]
}

pub const BITRATE_KBPS_MIN: u32 = 1_000;
pub const BITRATE_KBPS_MAX: u32 = 100_000;
pub const EYE_EXTENT_MIN: u32 = 256;
pub const EYE_EXTENT_MAX: u32 = 2_560;
pub const REFRESH_HZ_MIN: u32 = 60;
pub const REFRESH_HZ_MAX: u32 = 120;
/// Render scale bounds in percent (`RenderScaleMille` 500..=1500).
pub const SCALE_PERCENT_MIN: u16 = 50;
pub const SCALE_PERCENT_MAX: u16 = 150;
pub const AUDIO_VOLUME_PERCENT_MIN: u16 = 0;
pub const AUDIO_VOLUME_PERCENT_MAX: u16 = 150;
pub const MIC_GAIN_PERCENT_MIN: u16 = 0;
pub const MIC_GAIN_PERCENT_MAX: u16 = 200;
pub const DESKTOP_BITRATE_KBPS_MIN: u32 = 2_000;
pub const DESKTOP_BITRATE_KBPS_MAX: u32 = 50_000;
pub const DESKTOP_BITRATE_KBPS_DEFAULT: u32 = snail_protocol::DESKTOP_BITRATE_DEFAULT_KBPS;

/// Default bitrate for an eye size when none is configured.
pub fn default_bitrate_kbps_for_eye(eye_width: u32, eye_height: u32) -> u32 {
    let pixels = u64::from(eye_width).saturating_mul(u64::from(eye_height));
    if pixels >= 1_800 * 1_800 {
        80_000
    } else if pixels >= 1_500 * 1_500 {
        70_000
    } else if pixels >= 1_280 * 1_280 {
        60_000
    } else if pixels >= 1_280 * 720 {
        50_000
    } else if pixels >= 640 * 720 {
        25_000
    } else {
        8_000
    }
}

/// Current value of every server setting.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ServerSettings {
    pub eye_width: u32,
    pub eye_height: u32,
    pub refresh_hz: u32,
    pub bitrate_kbps: u32,
    pub abr: bool,
    pub auto_drs: bool,
    /// Last manual scale. While Auto-DRS is on the live scale moves on its own.
    pub render_scale_percent: u16,
    pub drs_min_percent: u16,
    pub drs_max_percent: u16,
    pub resample: ResampleQuality,
    pub codec: CodecPreference,
    pub ssw_mode: SswMode,
    pub ssw_budget_kbps: u32,
    pub ssw_estimator: SswEstimator,
    pub audio_enabled: bool,
    pub audio_volume_percent: u16,
    pub mic_enabled: bool,
    pub mic_gain_percent: u16,
    /// Index into [`DESKTOP_RESOLUTION_OPTIONS`].
    pub desktop_resolution: u8,
    pub desktop_bitrate_kbps: u32,
    /// Clips and OBS mirror (settings 29–36), off by default.
    pub streamers: crate::streamers::StreamersSettings,
    /// Controller tracking-loss safeguards (setting 37), off by default.
    pub controller_safeguards: bool,
}

impl Default for ServerSettings {
    fn default() -> Self {
        Self {
            eye_width: 640,
            eye_height: 360,
            refresh_hz: 90,
            bitrate_kbps: default_bitrate_kbps_for_eye(640, 360),
            abr: true,
            auto_drs: false,
            render_scale_percent: 100,
            drs_min_percent: 70,
            drs_max_percent: 100,
            resample: ResampleQuality::Lanczos2Cas,
            codec: CodecPreference::Auto,
            // RFC-0007 §3 / decision S1: `auto` now that the headset
            // synthesizes (PR-8). It only covers late and lost frames.
            ssw_mode: SswMode::Auto,
            ssw_budget_kbps: SSW_BUDGET_KBPS_DEFAULT,
            ssw_estimator: SswEstimator::Pc,
            audio_enabled: true,
            audio_volume_percent: 100,
            mic_enabled: true,
            mic_gain_percent: 100,
            desktop_resolution: 0,
            desktop_bitrate_kbps: DESKTOP_BITRATE_KBPS_DEFAULT,
            streamers: crate::streamers::StreamersSettings::default(),
            controller_safeguards: false,
        }
    }
}

impl ServerSettings {
    pub const fn bitrate_bps(&self) -> u32 {
        self.bitrate_kbps.saturating_mul(1_000)
    }

    pub const fn refresh_millihz(&self) -> u32 {
        self.refresh_hz.saturating_mul(1_000)
    }

    pub const fn render_scale_mille(&self) -> u16 {
        self.render_scale_percent.saturating_mul(10)
    }

    pub const fn drs_min_mille(&self) -> u16 {
        self.drs_min_percent.saturating_mul(10)
    }

    pub const fn drs_max_mille(&self) -> u16 {
        self.drs_max_percent.saturating_mul(10)
    }

    pub fn value(&self, key: SettingKey) -> SettingValue {
        match key {
            SettingKey::BitrateKbps => SettingValue::U32(self.bitrate_kbps),
            SettingKey::RenderScalePercent => {
                SettingValue::U32(u32::from(self.render_scale_percent))
            }
            SettingKey::EyeWidth => SettingValue::U32(self.eye_width),
            SettingKey::EyeHeight => SettingValue::U32(self.eye_height),
            SettingKey::RefreshHz => SettingValue::U32(self.refresh_hz),
            SettingKey::Codec => SettingValue::Choice(self.codec.index()),
            SettingKey::Abr => SettingValue::Bool(self.abr),
            SettingKey::AutoDrs => SettingValue::Bool(self.auto_drs),
            SettingKey::DrsMinPercent => SettingValue::U32(u32::from(self.drs_min_percent)),
            SettingKey::DrsMaxPercent => SettingValue::U32(u32::from(self.drs_max_percent)),
            SettingKey::Resample => SettingValue::Choice(resample_index(self.resample)),
            SettingKey::SswMode => SettingValue::Choice(self.ssw_mode.index()),
            SettingKey::SswMotionBudgetKbps => SettingValue::U32(self.ssw_budget_kbps),
            SettingKey::SswEstimator => SettingValue::Choice(self.ssw_estimator.index()),
            SettingKey::AudioEnabled => SettingValue::Bool(self.audio_enabled),
            SettingKey::AudioVolumePercent => {
                SettingValue::U32(u32::from(self.audio_volume_percent))
            }
            SettingKey::MicEnabled => SettingValue::Bool(self.mic_enabled),
            SettingKey::MicGainPercent => SettingValue::U32(u32::from(self.mic_gain_percent)),
            SettingKey::DesktopResolution => SettingValue::Choice(self.desktop_resolution),
            SettingKey::DesktopBitrateKbps => SettingValue::U32(self.desktop_bitrate_kbps),
            SettingKey::ClipsEnabled => SettingValue::Bool(self.streamers.clips_enabled),
            SettingKey::ClipSeconds => SettingValue::Choice(self.streamers.clip_seconds),
            SettingKey::ClipQuality => SettingValue::Choice(self.streamers.clip_quality as u8),
            SettingKey::ClipMic => SettingValue::Bool(self.streamers.clip_mic),
            SettingKey::MirrorEnabled => SettingValue::Bool(self.streamers.mirror_enabled),
            SettingKey::SpectatorResolution => SettingValue::Choice(self.streamers.resolution),
            SettingKey::SpectatorView => SettingValue::Choice(self.streamers.view as u8),
            SettingKey::ClipCodec => SettingValue::Choice(self.streamers.codec as u8),
            SettingKey::ControllerSafeguards => SettingValue::Bool(self.controller_safeguards),
        }
    }

    /// Valid values of `key` given the other current settings (the manual
    /// render scale must stay inside the Auto-DRS bounds).
    pub fn range(&self, key: SettingKey) -> SettingRange {
        let u32_range = |min: u32, max: u32, step: u32| SettingRange::U32 { min, max, step };
        let scale_range = || {
            u32_range(
                u32::from(SCALE_PERCENT_MIN),
                u32::from(SCALE_PERCENT_MAX),
                5,
            )
        };
        match key {
            SettingKey::BitrateKbps => u32_range(BITRATE_KBPS_MIN, BITRATE_KBPS_MAX, 1_000),
            SettingKey::RenderScalePercent => u32_range(
                u32::from(self.drs_min_percent),
                u32::from(self.drs_max_percent),
                5,
            ),
            SettingKey::EyeWidth | SettingKey::EyeHeight => {
                u32_range(EYE_EXTENT_MIN, EYE_EXTENT_MAX, 16)
            }
            SettingKey::RefreshHz => u32_range(REFRESH_HZ_MIN, REFRESH_HZ_MAX, 1),
            SettingKey::Codec => SettingRange::Choice {
                options: CodecPreference::OPTIONS,
            },
            SettingKey::Abr
            | SettingKey::AutoDrs
            | SettingKey::AudioEnabled
            | SettingKey::MicEnabled
            | SettingKey::ClipsEnabled
            | SettingKey::ClipMic
            | SettingKey::MirrorEnabled
            | SettingKey::ControllerSafeguards => SettingRange::Bool,
            SettingKey::ClipSeconds => SettingRange::Choice {
                options: CLIP_SECONDS_NAMES,
            },
            SettingKey::ClipQuality => SettingRange::Choice {
                options: CLIP_QUALITY_OPTIONS,
            },
            SettingKey::SpectatorResolution => SettingRange::Choice {
                options: SPECTATOR_RESOLUTION_OPTIONS,
            },
            SettingKey::SpectatorView => SettingRange::Choice {
                options: SPECTATOR_VIEW_OPTIONS,
            },
            SettingKey::ClipCodec => SettingRange::Choice {
                options: CLIP_CODEC_OPTIONS,
            },
            SettingKey::DrsMinPercent | SettingKey::DrsMaxPercent => scale_range(),
            SettingKey::Resample => SettingRange::Choice {
                options: RESAMPLE_OPTIONS,
            },
            SettingKey::SswMode => SettingRange::Choice {
                options: SswMode::OPTIONS,
            },
            SettingKey::SswMotionBudgetKbps => u32_range(
                SSW_BUDGET_KBPS_MIN,
                SSW_BUDGET_KBPS_MAX,
                SSW_BUDGET_KBPS_STEP,
            ),
            SettingKey::SswEstimator => SettingRange::Choice {
                options: SswEstimator::OPTIONS,
            },
            SettingKey::AudioVolumePercent => u32_range(
                u32::from(AUDIO_VOLUME_PERCENT_MIN),
                u32::from(AUDIO_VOLUME_PERCENT_MAX),
                5,
            ),
            SettingKey::MicGainPercent => u32_range(
                u32::from(MIC_GAIN_PERCENT_MIN),
                u32::from(MIC_GAIN_PERCENT_MAX),
                5,
            ),
            SettingKey::DesktopResolution => SettingRange::Choice {
                options: DESKTOP_RESOLUTION_OPTIONS,
            },
            SettingKey::DesktopBitrateKbps => {
                u32_range(DESKTOP_BITRATE_KBPS_MIN, DESKTOP_BITRATE_KBPS_MAX, 1_000)
            }
        }
    }

    /// Checks `value` against the range of `key` in the current settings.
    pub fn check(&self, change: SettingChange) -> Result<(), RejectReason> {
        self.range(change.key).check(change.value)
    }

    /// Stores a value already accepted by [`Self::check`] (or by the caller's
    /// own validation). Values of the wrong kind are ignored.
    pub(crate) fn store(&mut self, change: SettingChange) {
        let narrow = |value: u32| u16::try_from(value).unwrap_or(u16::MAX);
        match (change.key, change.value) {
            (SettingKey::BitrateKbps, SettingValue::U32(value)) => self.bitrate_kbps = value,
            (SettingKey::RenderScalePercent, SettingValue::U32(value)) => {
                self.render_scale_percent = narrow(value);
            }
            (SettingKey::EyeWidth, SettingValue::U32(value)) => self.eye_width = value,
            (SettingKey::EyeHeight, SettingValue::U32(value)) => self.eye_height = value,
            (SettingKey::RefreshHz, SettingValue::U32(value)) => self.refresh_hz = value,
            (SettingKey::Codec, SettingValue::Choice(index)) => {
                if let Some(codec) = CodecPreference::from_index(index) {
                    self.codec = codec;
                }
            }
            (SettingKey::Abr, SettingValue::Bool(value)) => self.abr = value,
            (SettingKey::AutoDrs, SettingValue::Bool(value)) => self.auto_drs = value,
            (SettingKey::DrsMinPercent, SettingValue::U32(value)) => {
                self.drs_min_percent = narrow(value);
            }
            (SettingKey::DrsMaxPercent, SettingValue::U32(value)) => {
                self.drs_max_percent = narrow(value);
            }
            (SettingKey::Resample, SettingValue::Choice(index)) => {
                if let Some(quality) = resample_from_index(index) {
                    self.resample = quality;
                }
            }
            (SettingKey::SswMode, SettingValue::Choice(index)) => {
                if let Some(mode) = SswMode::from_index(index) {
                    self.ssw_mode = mode;
                }
            }
            (SettingKey::SswMotionBudgetKbps, SettingValue::U32(value)) => {
                self.ssw_budget_kbps = value;
            }
            (SettingKey::SswEstimator, SettingValue::Choice(index)) => {
                if let Some(estimator) = SswEstimator::from_index(index) {
                    self.ssw_estimator = estimator;
                }
            }
            (SettingKey::AudioEnabled, SettingValue::Bool(value)) => self.audio_enabled = value,
            (SettingKey::AudioVolumePercent, SettingValue::U32(value)) => {
                self.audio_volume_percent = narrow(value);
            }
            (SettingKey::MicEnabled, SettingValue::Bool(value)) => self.mic_enabled = value,
            (SettingKey::MicGainPercent, SettingValue::U32(value)) => {
                self.mic_gain_percent = narrow(value);
            }
            (SettingKey::DesktopResolution, SettingValue::Choice(index)) => {
                if usize::from(index) < DESKTOP_RESOLUTION_OPTIONS.len() {
                    self.desktop_resolution = index;
                }
            }
            (SettingKey::DesktopBitrateKbps, SettingValue::U32(value)) => {
                self.desktop_bitrate_kbps = value;
            }
            (SettingKey::ClipsEnabled, SettingValue::Bool(value)) => {
                self.streamers.clips_enabled = value;
            }
            (SettingKey::ClipSeconds, SettingValue::Choice(index)) => {
                if usize::from(index) < CLIP_SECONDS_NAMES.len() {
                    self.streamers.clip_seconds = index;
                }
            }
            (SettingKey::ClipQuality, SettingValue::Choice(index)) => {
                if let Some(quality) = snail_protocol::ClipQuality::from_index(index) {
                    self.streamers.clip_quality = quality;
                }
            }
            (SettingKey::ClipMic, SettingValue::Bool(value)) => self.streamers.clip_mic = value,
            (SettingKey::MirrorEnabled, SettingValue::Bool(value)) => {
                self.streamers.mirror_enabled = value;
            }
            (SettingKey::SpectatorResolution, SettingValue::Choice(index)) => {
                if usize::from(index) < SPECTATOR_RESOLUTION_OPTIONS.len() {
                    self.streamers.resolution = index;
                }
            }
            (SettingKey::SpectatorView, SettingValue::Choice(index)) => {
                if let Some(view) = snail_protocol::SpectatorView::from_index(index) {
                    self.streamers.view = view;
                }
            }
            (SettingKey::ClipCodec, SettingValue::Choice(index)) => {
                if let Some(codec) = snail_protocol::ClipCodec::from_index(index) {
                    self.streamers.codec = codec;
                }
            }
            (SettingKey::ControllerSafeguards, SettingValue::Bool(value)) => {
                self.controller_safeguards = value;
            }
            _ => {}
        }
    }

    /// Every setting with its value, range and apply class.
    pub fn snapshot(&self, revision: u32) -> SettingsSnapshot {
        SettingsSnapshot {
            revision,
            entries: SettingKey::ALL
                .into_iter()
                .map(|key| SettingEntry {
                    key,
                    value: self.value(key),
                    range: self.range(key),
                    apply: key.apply_class(),
                })
                .collect(),
        }
    }

    /// Human-readable value of `key` (`50 Mbps`, `on`, `lanczos`…).
    pub fn display(&self, key: SettingKey) -> String {
        match key {
            SettingKey::BitrateKbps => format!("{} Mbps", format_mbps(self.bitrate_kbps)),
            SettingKey::RenderScalePercent => format!("{} %", self.render_scale_percent),
            SettingKey::EyeWidth => format!("{} px", self.eye_width),
            SettingKey::EyeHeight => format!("{} px", self.eye_height),
            SettingKey::RefreshHz => format!("{} Hz", self.refresh_hz),
            SettingKey::Codec => self.codec.name().to_owned(),
            SettingKey::Abr => on_off(self.abr).to_owned(),
            SettingKey::AutoDrs => on_off(self.auto_drs).to_owned(),
            SettingKey::DrsMinPercent => format!("{} %", self.drs_min_percent),
            SettingKey::DrsMaxPercent => format!("{} %", self.drs_max_percent),
            SettingKey::Resample => resample_name(self.resample).to_owned(),
            SettingKey::SswMode => self.ssw_mode.name().to_owned(),
            SettingKey::SswMotionBudgetKbps => format!("{} kbps", self.ssw_budget_kbps),
            SettingKey::SswEstimator => self.ssw_estimator.name().to_owned(),
            SettingKey::AudioEnabled => on_off(self.audio_enabled).to_owned(),
            SettingKey::AudioVolumePercent => format!("{} %", self.audio_volume_percent),
            SettingKey::MicEnabled => on_off(self.mic_enabled).to_owned(),
            SettingKey::MicGainPercent => format!("{} %", self.mic_gain_percent),
            SettingKey::DesktopResolution => DESKTOP_RESOLUTION_OPTIONS
                .get(usize::from(self.desktop_resolution))
                .copied()
                .unwrap_or("native")
                .to_owned(),
            SettingKey::DesktopBitrateKbps => {
                format!("{} Mbps", format_mbps(self.desktop_bitrate_kbps))
            }
            SettingKey::ClipsEnabled => on_off(self.streamers.clips_enabled).to_owned(),
            SettingKey::ClipSeconds => format!("{} s", self.streamers.clip_window_s()),
            SettingKey::ClipQuality => {
                choice_name(CLIP_QUALITY_OPTIONS, self.streamers.clip_quality as u8)
            }
            SettingKey::ClipMic => on_off(self.streamers.clip_mic).to_owned(),
            SettingKey::MirrorEnabled => on_off(self.streamers.mirror_enabled).to_owned(),
            SettingKey::SpectatorResolution => {
                choice_name(SPECTATOR_RESOLUTION_OPTIONS, self.streamers.resolution)
            }
            SettingKey::SpectatorView => {
                choice_name(SPECTATOR_VIEW_OPTIONS, self.streamers.view as u8)
            }
            SettingKey::ClipCodec => choice_name(CLIP_CODEC_OPTIONS, self.streamers.codec as u8),
            SettingKey::ControllerSafeguards => on_off(self.controller_safeguards).to_owned(),
        }
    }
}

fn choice_name(options: &[&str], index: u8) -> String {
    options
        .get(usize::from(index))
        .copied()
        .unwrap_or("?")
        .to_owned()
}

pub(crate) const fn on_off(value: bool) -> &'static str {
    if value {
        "on"
    } else {
        "off"
    }
}

/// `50000` → `50`, `37500` → `37.5`.
pub(crate) fn format_mbps(kbps: u32) -> String {
    let (whole, fraction) = (kbps / 1_000, kbps % 1_000);
    if fraction == 0 {
        whole.to_string()
    } else {
        format!("{whole}.{fraction:03}")
            .trim_end_matches('0')
            .to_owned()
    }
}

/// Parses `50`, `37.5` or `12.345` Mbps into kbit/s.
pub(crate) fn parse_mbps(text: &str) -> Option<u32> {
    let (whole, fraction) = text.split_once('.').unwrap_or((text, ""));
    if whole.is_empty()
        || fraction.len() > 3
        || !text.bytes().all(|b| b.is_ascii_digit() || b == b'.')
    {
        return None;
    }
    let whole: u32 = whole.parse().ok()?;
    let fraction: u32 = if fraction.is_empty() {
        0
    } else {
        format!("{fraction:0<3}").parse().ok()?
    };
    whole.checked_mul(1_000)?.checked_add(fraction)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wire_ids_are_stable() {
        let ids: Vec<u16> = SettingKey::ALL.into_iter().map(SettingKey::id).collect();
        let want: Vec<u16> = (1..=11).chain(15..=23).chain(29..=37).collect();
        assert_eq!(ids, want);
        assert_eq!(SettingKey::from_id(11), Some(SettingKey::Resample));
        assert_eq!(SettingKey::from_id(12), None, "FEC mode is reserved");
        assert_eq!(SettingKey::from_id(14), None, "desktop source is reserved");
        assert_eq!(SettingKey::from_id(24), None, "left for the body trackers");
        assert_eq!(SettingKey::from_id(29), Some(SettingKey::ClipsEnabled));
        assert_eq!(SettingKey::from_id(36), Some(SettingKey::ClipCodec));
        assert_eq!(
            SettingKey::from_id(37),
            Some(SettingKey::ControllerSafeguards)
        );
        assert_eq!(SettingKey::from_id(38), None);
        assert_eq!(SettingKey::from_id(15), Some(SettingKey::SswMode));
        assert_eq!(SettingKey::from_id(18), Some(SettingKey::AudioEnabled));
        assert_eq!(SettingKey::from_id(21), Some(SettingKey::MicGainPercent));
        assert_eq!(SettingKey::from_id(22), Some(SettingKey::DesktopResolution));
        assert_eq!(
            SettingKey::from_id(23),
            Some(SettingKey::DesktopBitrateKbps)
        );
        assert_eq!(SettingKey::from_id(0), None);
    }

    #[test]
    fn names_round_trip_and_are_unique() {
        for key in SettingKey::ALL {
            assert_eq!(SettingKey::from_name(key.name()), Some(key));
        }
        assert_eq!(SettingKey::from_name("fec"), None);
    }

    #[test]
    fn snapshot_lists_every_key_with_its_range() {
        let settings = ServerSettings::default();
        let snapshot = settings.snapshot(7);
        assert_eq!(snapshot.revision, 7);
        assert_eq!(snapshot.entries.len(), SettingKey::ALL.len());
        let scale = snapshot.get(SettingKey::RenderScalePercent).unwrap();
        assert_eq!(
            scale.range,
            SettingRange::U32 {
                min: 70,
                max: 100,
                step: 5
            }
        );
        assert_eq!(scale.apply, ApplyClass::Live);
        assert_eq!(
            snapshot.get(SettingKey::EyeWidth).unwrap().apply,
            ApplyClass::RestartsStream
        );
        assert_eq!(
            snapshot.get(SettingKey::Codec).unwrap().apply,
            ApplyClass::NextLaunch
        );
        assert_eq!(
            snapshot.get(SettingKey::Resample).unwrap().value,
            SettingValue::Choice(0)
        );
        assert_eq!(
            snapshot.get(SettingKey::AutoDrs).unwrap().value,
            SettingValue::Bool(false)
        );
    }

    #[test]
    fn check_rejects_wrong_kind_and_out_of_range() {
        let settings = ServerSettings::default();
        let check = |key, value| settings.check(SettingChange::new(key, value));
        assert_eq!(check(SettingKey::Abr, SettingValue::Bool(false)), Ok(()));
        assert_eq!(
            check(SettingKey::Abr, SettingValue::U32(1)),
            Err(RejectReason::WrongKind)
        );
        assert_eq!(
            check(SettingKey::BitrateKbps, SettingValue::U32(100_001)),
            Err(RejectReason::OutOfRange)
        );
        assert_eq!(
            check(SettingKey::RenderScalePercent, SettingValue::U32(120)),
            Err(RejectReason::OutOfRange),
            "the manual scale must stay inside the DRS bounds"
        );
        assert_eq!(
            parse_resample("sgsr"),
            Some(ResampleQuality::Sgsr)
        );
        assert_eq!(
            check(SettingKey::Resample, SettingValue::Choice(3)),
            Ok(())
        );
        assert_eq!(
            check(SettingKey::Resample, SettingValue::Choice(4)),
            Err(RejectReason::OutOfRange)
        );
    }

    #[test]
    fn store_updates_typed_fields() {
        let mut settings = ServerSettings::default();
        settings.store(SettingChange::new(
            SettingKey::Codec,
            SettingValue::Choice(2),
        ));
        settings.store(SettingChange::new(
            SettingKey::Resample,
            SettingValue::Choice(2),
        ));
        settings.store(SettingChange::new(
            SettingKey::DrsMaxPercent,
            SettingValue::U32(120),
        ));
        assert_eq!(settings.codec, CodecPreference::Hevc);
        assert_eq!(settings.resample, ResampleQuality::Bilinear);
        assert_eq!(settings.drs_max_mille(), 1_200);
    }

    #[test]
    fn mbps_parsing_and_formatting() {
        assert_eq!(parse_mbps("50"), Some(50_000));
        assert_eq!(parse_mbps("37.5"), Some(37_500));
        assert_eq!(parse_mbps("12.345"), Some(12_345));
        assert_eq!(parse_mbps("1.2345"), None);
        assert_eq!(parse_mbps("-3"), None);
        assert_eq!(parse_mbps(".5"), None);
        assert_eq!(parse_mbps("1.2.3"), None);
        assert_eq!(format_mbps(50_000), "50");
        assert_eq!(format_mbps(37_500), "37.5");
        assert_eq!(format_mbps(12_345), "12.345");
    }

    #[test]
    fn default_bitrate_matches_previous_table() {
        assert_eq!(default_bitrate_kbps_for_eye(640, 360), 8_000);
        assert_eq!(default_bitrate_kbps_for_eye(1_600, 1_792), 70_000);
        assert_eq!(default_bitrate_kbps_for_eye(1_832, 1_920), 80_000);
    }
}
