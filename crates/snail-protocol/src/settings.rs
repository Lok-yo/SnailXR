//! v0.7 settings values carried by `SettingsSnapshot`, `SettingsUpdate` and
//! `SettingsResult` (RFC-0006, capability `SETTINGS_V1`).

/// Stable identity of one setting.
///
/// IDs are never reused, even after a setting is removed. A receiver ignores
/// IDs it does not know and answers them with [`SettingOutcome::Unsupported`].
/// Zero is reserved.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
#[repr(transparent)]
pub struct SettingId(u16);

impl SettingId {
    /// Target video bitrate in kilobits per second (`U32`).
    pub const BITRATE_KBPS: Self = Self(1);
    /// Manual render scale in percent (`U32`).
    pub const RENDER_SCALE_PERCENT: Self = Self(2);
    /// Per-eye stream width in pixels (`U32`).
    pub const EYE_WIDTH: Self = Self(3);
    /// Per-eye stream height in pixels (`U32`).
    pub const EYE_HEIGHT: Self = Self(4);
    /// Stream refresh rate in hertz (`U32`).
    pub const REFRESH_HZ: Self = Self(5);
    /// Codec preference (`Enum`: 0 auto, 1 AVC, 2 HEVC).
    pub const CODEC: Self = Self(6);
    /// Adaptive bitrate (`Bool`).
    pub const ABR: Self = Self(7);
    /// Automatic render scale (`Bool`).
    pub const AUTO_DRS: Self = Self(8);
    /// Lower Auto-DRS bound in percent (`U32`).
    pub const DRS_MIN_PERCENT: Self = Self(9);
    /// Upper Auto-DRS bound in percent (`U32`).
    pub const DRS_MAX_PERCENT: Self = Self(10);
    /// Resampling filter (`Enum`: 0 Lanczos, 1 bilinear + CAS, 2 bilinear).
    pub const RESAMPLE: Self = Self(11);
    /// Reserved: FEC mode.
    pub const FEC_MODE: Self = Self(12);
    /// Reserved: desktop capture frames per second.
    pub const CAPTURE_FPS: Self = Self(13);
    /// Reserved: active desktop source.
    pub const DESKTOP_SOURCE: Self = Self(14);
    /// Synchronous spacewarp mode (`Enum`: 0 off, 1 auto, 2 locked half,
    /// 3 adaptive; `Live`). Only listed after negotiating `SSW_V1` (RFC-0007).
    pub const SSW_MODE: Self = Self(15);
    /// Motion-field bitrate budget in kbps (`U32`, 250–8,000 in steps of 250,
    /// default 2,000; `Live`). Only listed after negotiating `SSW_V1`.
    pub const SSW_MOTION_BUDGET_KBPS: Self = Self(16);
    /// Where motion is estimated (`Enum`: 0 PC, 1 headset, reserved for
    /// PR-12; `Live`). Only listed after negotiating `SSW_V1`.
    pub const SSW_ESTIMATOR: Self = Self(17);
    /// PC-to-headset audio streaming enabled (`Bool`; `Live`). Only listed
    /// after negotiating `AUDIO_V1` (RFC-0008).
    pub const AUDIO_ENABLED: Self = Self(18);
    /// PC-to-headset audio playback volume in percent (`U32`, 0–150 in steps
    /// of 5, default 100; `Live`). Only listed after negotiating `AUDIO_V1`.
    pub const AUDIO_VOLUME_PERCENT: Self = Self(19);
    /// Headset-to-PC microphone uplink enabled (`Bool`; `Live`). Only listed
    /// after negotiating `MIC_V1` (RFC-0008).
    pub const MIC_ENABLED: Self = Self(20);
    /// Headset-to-PC microphone uplink gain in percent (`U32`, 0–200 in steps
    /// of 5, default 100; `Live`). Only listed after negotiating `MIC_V1`.
    pub const MIC_GAIN_PERCENT: Self = Self(21);
    /// Encoded size of the desktop (`Enum`: 0 native, 1 900p, 2 720p, 3 540p;
    /// never above the monitor; `Live`). Applies to desktop mode and to the
    /// native desktop layer. Only listed after negotiating `DESKTOP_LAYER_V1`.
    pub const DESKTOP_RESOLUTION: Self = Self(22);
    /// Bitrate of the desktop video in kbps (`U32`, 2,000–50,000 in steps of
    /// 1,000, default 20,000; `Live`). Only listed after negotiating
    /// `DESKTOP_LAYER_V1`.
    pub const DESKTOP_BITRATE_KBPS: Self = Self(23);
    // 24–28 are left for the estimated body trackers (`BODY_V1`).
    /// Clip replay buffer recording (`Bool`, default off; `Live`). Only
    /// listed after negotiating `STREAMERS_V1` (RFC-0010).
    pub const CLIPS_ENABLED: Self = Self(29);
    /// Clip window (`Enum` index into [`crate::CLIP_SECONDS_OPTIONS`],
    /// default 30 s, at most five minutes; `Live`). `STREAMERS_V1` only.
    pub const CLIP_SECONDS: Self = Self(30);
    /// Clip quality (`Enum`, [`crate::ClipQuality`], default high; `Live`).
    /// `STREAMERS_V1` only.
    pub const CLIP_QUALITY: Self = Self(31);
    /// Add the headset microphone as a second clip audio track (`Bool`,
    /// default off; `Live`). `STREAMERS_V1` only.
    pub const CLIP_MIC: Self = Self(32);
    /// OBS mirror socket (`Bool`, default off; `Live`). `STREAMERS_V1` only.
    pub const MIRROR_ENABLED: Self = Self(33);
    /// Spectator output height (`Enum` index into
    /// [`crate::SPECTATOR_HEIGHTS`], default 1080p; `Live`). `STREAMERS_V1` only.
    pub const SPECTATOR_RESOLUTION: Self = Self(34);
    /// Spectator framing (`Enum`, [`crate::SpectatorView`], default 16:9;
    /// `Live`). `STREAMERS_V1` only.
    pub const SPECTATOR_VIEW: Self = Self(35);
    /// Clip video codec (`Enum`, [`crate::ClipCodec`], default H.264;
    /// `Live`). `STREAMERS_V1` only.
    pub const CLIP_CODEC: Self = Self(36);
    /// Hold controllers where they were when the headset loses sight of them,
    /// instead of letting the game extrapolate (`Bool`, default off; `Live`).
    /// No capability bit: a PC that does not list it simply has no such row.
    pub const CONTROLLER_SAFEGUARDS: Self = Self(37);

    /// Creates a nonzero setting ID.
    pub const fn new(value: u16) -> Option<Self> {
        if value == 0 {
            None
        } else {
            Some(Self(value))
        }
    }

    /// Returns the wire value.
    pub const fn get(self) -> u16 {
        self.0
    }
}

/// Options of [`SettingId::DESKTOP_RESOLUTION`]: output height in pixels,
/// `None` for the monitor's own size.
pub const DESKTOP_RESOLUTION_HEIGHTS: [Option<u32>; 4] = [None, Some(900), Some(720), Some(540)];

/// Advertised range of [`SettingId::DESKTOP_RESOLUTION`].
pub const DESKTOP_RESOLUTION_RANGE: SettingRange = SettingRange::Enum {
    options: DESKTOP_RESOLUTION_HEIGHTS.len() as u8,
};

/// Default desktop video bitrate in kbps ([`SettingId::DESKTOP_BITRATE_KBPS`]).
pub const DESKTOP_BITRATE_DEFAULT_KBPS: u32 = 20_000;

/// Advertised range of [`SettingId::DESKTOP_BITRATE_KBPS`].
pub const DESKTOP_BITRATE_RANGE: SettingRange = SettingRange::U32 {
    minimum: 2_000,
    maximum: 50_000,
    step: 1_000,
};

/// Wire type of a setting value.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
#[repr(u8)]
pub enum SettingKind {
    /// `0` or `1`.
    Bool = 0,
    /// Unsigned integer.
    U32 = 1,
    /// Finite IEEE-754 single precision value.
    F32 = 2,
    /// Index into a list of options known to both sides.
    Enum = 3,
}

impl SettingKind {
    pub(crate) const fn from_wire(value: u8) -> Option<Self> {
        match value {
            0 => Some(Self::Bool),
            1 => Some(Self::U32),
            2 => Some(Self::F32),
            3 => Some(Self::Enum),
            _ => None,
        }
    }
}

/// One typed setting value. On the wire every value takes four bytes.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum SettingValue {
    /// Switch.
    Bool(bool),
    /// Unsigned integer.
    U32(u32),
    /// Finite floating point value.
    F32(f32),
    /// Option index.
    Enum(u8),
}

impl SettingValue {
    /// Wire type of this value.
    pub const fn kind(self) -> SettingKind {
        match self {
            Self::Bool(_) => SettingKind::Bool,
            Self::U32(_) => SettingKind::U32,
            Self::F32(_) => SettingKind::F32,
            Self::Enum(_) => SettingKind::Enum,
        }
    }

    pub(crate) fn to_wire(self) -> u32 {
        match self {
            Self::Bool(value) => u32::from(value),
            Self::U32(value) => value,
            Self::F32(value) => value.to_bits(),
            Self::Enum(value) => u32::from(value),
        }
    }

    pub(crate) fn from_wire(kind: SettingKind, bits: u32) -> Option<Self> {
        match kind {
            SettingKind::Bool => match bits {
                0 => Some(Self::Bool(false)),
                1 => Some(Self::Bool(true)),
                _ => None,
            },
            SettingKind::U32 => Some(Self::U32(bits)),
            SettingKind::F32 => {
                let value = f32::from_bits(bits);
                value.is_finite().then_some(Self::F32(value))
            }
            SettingKind::Enum => u8::try_from(bits).ok().map(Self::Enum),
        }
    }

    pub(crate) fn is_valid(self) -> bool {
        match self {
            Self::F32(value) => value.is_finite(),
            _ => true,
        }
    }
}

/// One requested value in a `SettingsUpdate`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SettingEntry {
    /// Setting being changed.
    pub id: SettingId,
    /// Requested value.
    pub value: SettingValue,
}

/// Values a setting accepts, as advertised in a `SettingsSnapshot`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum SettingRange {
    /// Any boolean.
    Bool,
    /// Inclusive integer range with a nonzero step.
    U32 {
        /// Smallest accepted value.
        minimum: u32,
        /// Largest accepted value.
        maximum: u32,
        /// Suggested increment for UI controls (`>= 1`).
        step: u32,
    },
    /// Inclusive finite range. A zero step means continuous.
    F32 {
        /// Smallest accepted value.
        minimum: f32,
        /// Largest accepted value.
        maximum: f32,
        /// Suggested increment for UI controls (`>= 0`).
        step: f32,
    },
    /// Option indices `0..options`.
    Enum {
        /// Number of options (`>= 1`).
        options: u8,
    },
}

impl SettingRange {
    /// Wire type of the values in this range.
    pub const fn kind(self) -> SettingKind {
        match self {
            Self::Bool => SettingKind::Bool,
            Self::U32 { .. } => SettingKind::U32,
            Self::F32 { .. } => SettingKind::F32,
            Self::Enum { .. } => SettingKind::Enum,
        }
    }

    /// Whether `value` has this range's kind and lies inside it.
    pub fn contains(self, value: SettingValue) -> bool {
        match (self, value) {
            (Self::Bool, SettingValue::Bool(_)) => true,
            (
                Self::U32 {
                    minimum, maximum, ..
                },
                SettingValue::U32(value),
            ) => (minimum..=maximum).contains(&value),
            (
                Self::F32 {
                    minimum, maximum, ..
                },
                SettingValue::F32(value),
            ) => value.is_finite() && (minimum..=maximum).contains(&value),
            (Self::Enum { options }, SettingValue::Enum(value)) => value < options,
            _ => false,
        }
    }

    pub(crate) fn is_valid(self) -> bool {
        match self {
            Self::Bool => true,
            Self::U32 {
                minimum,
                maximum,
                step,
            } => minimum <= maximum && step >= 1,
            Self::F32 {
                minimum,
                maximum,
                step,
            } => {
                minimum.is_finite()
                    && maximum.is_finite()
                    && step.is_finite()
                    && minimum <= maximum
                    && step >= 0.0
            }
            Self::Enum { options } => options >= 1,
        }
    }

    pub(crate) fn to_wire(self) -> [u32; 3] {
        match self {
            Self::Bool => [0; 3],
            Self::U32 {
                minimum,
                maximum,
                step,
            } => [minimum, maximum, step],
            Self::F32 {
                minimum,
                maximum,
                step,
            } => [minimum.to_bits(), maximum.to_bits(), step.to_bits()],
            Self::Enum { options } => [u32::from(options), 0, 0],
        }
    }

    pub(crate) fn from_wire(kind: SettingKind, words: [u32; 3]) -> Option<Self> {
        let range = match kind {
            SettingKind::Bool => (words == [0; 3]).then_some(Self::Bool)?,
            SettingKind::U32 => Self::U32 {
                minimum: words[0],
                maximum: words[1],
                step: words[2],
            },
            SettingKind::F32 => Self::F32 {
                minimum: f32::from_bits(words[0]),
                maximum: f32::from_bits(words[1]),
                step: f32::from_bits(words[2]),
            },
            SettingKind::Enum if words[1] == 0 && words[2] == 0 => Self::Enum {
                options: u8::try_from(words[0]).ok()?,
            },
            SettingKind::Enum => return None,
        };
        range.is_valid().then_some(range)
    }
}

/// When a change to a setting takes effect.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
#[repr(u8)]
pub enum SettingApply {
    /// Immediately, without interrupting the stream.
    Live = 0,
    /// After a new `StreamStart` and one keyframe.
    RestartsStream = 1,
    /// Only on the headset; the PC stores it but does not use it.
    ClientOnly = 2,
    /// The next time the server starts.
    NextLaunch = 3,
}

impl SettingApply {
    pub(crate) const fn from_wire(value: u8) -> Option<Self> {
        match value {
            0 => Some(Self::Live),
            1 => Some(Self::RestartsStream),
            2 => Some(Self::ClientOnly),
            3 => Some(Self::NextLaunch),
            _ => None,
        }
    }
}

/// One setting in a `SettingsSnapshot`: current value, accepted range and
/// how a change applies.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SettingDescriptor {
    /// Setting identity.
    pub id: SettingId,
    /// Current value; it has the range's kind and lies inside the range.
    pub value: SettingValue,
    /// Accepted values.
    pub range: SettingRange,
    /// When a change takes effect.
    pub apply: SettingApply,
}

/// Why one requested change was not applied.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
#[repr(u8)]
pub enum RejectReason {
    /// The value has another kind than the setting.
    WrongKind = 1,
    /// The value lies outside the advertised range.
    OutOfRange = 2,
    /// The value conflicts with another setting (for example DRS min > max).
    Conflict = 3,
    /// The server accepted the value but could not apply it.
    Failed = 4,
}

impl RejectReason {
    pub(crate) const fn from_wire(value: u8) -> Option<Self> {
        match value {
            1 => Some(Self::WrongKind),
            2 => Some(Self::OutOfRange),
            3 => Some(Self::Conflict),
            4 => Some(Self::Failed),
            _ => None,
        }
    }
}

/// Result of one requested change.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum SettingOutcome {
    /// The new value is in effect.
    Applied,
    /// The value was refused; the setting keeps its previous value.
    Rejected(RejectReason),
    /// The value is stored and the stream restarts to use it.
    RestartsStream,
    /// The receiver does not know this setting ID.
    Unsupported,
    /// `base_revision` was not current; nothing was applied.
    Stale,
    /// The value is stored and used the next time the server starts.
    NextLaunch,
}

impl SettingOutcome {
    pub(crate) const fn to_wire(self) -> [u8; 2] {
        match self {
            Self::Applied => [0, 0],
            Self::Rejected(reason) => [1, reason as u8],
            Self::RestartsStream => [2, 0],
            Self::Unsupported => [3, 0],
            Self::Stale => [4, 0],
            Self::NextLaunch => [5, 0],
        }
    }

    pub(crate) const fn from_wire(outcome: u8, reason: u8) -> Option<Self> {
        match (outcome, reason) {
            (0, 0) => Some(Self::Applied),
            (1, reason) => match RejectReason::from_wire(reason) {
                Some(reason) => Some(Self::Rejected(reason)),
                None => None,
            },
            (2, 0) => Some(Self::RestartsStream),
            (3, 0) => Some(Self::Unsupported),
            (4, 0) => Some(Self::Stale),
            (5, 0) => Some(Self::NextLaunch),
            _ => None,
        }
    }
}

/// Result for one entry of a `SettingsUpdate`, in the same order.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct SettingResult {
    /// Setting the result refers to.
    pub id: SettingId,
    /// What happened to the requested value.
    pub outcome: SettingOutcome,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values_round_trip_through_their_four_byte_form() {
        for value in [
            SettingValue::Bool(true),
            SettingValue::Bool(false),
            SettingValue::U32(80_000),
            SettingValue::F32(1.25),
            SettingValue::Enum(2),
        ] {
            assert_eq!(
                SettingValue::from_wire(value.kind(), value.to_wire()),
                Some(value)
            );
        }
        assert_eq!(SettingValue::from_wire(SettingKind::Bool, 2), None);
        assert_eq!(SettingValue::from_wire(SettingKind::Enum, 256), None);
        assert_eq!(
            SettingValue::from_wire(SettingKind::F32, f32::NAN.to_bits()),
            None
        );
    }

    #[test]
    fn ranges_reject_inverted_or_degenerate_bounds() {
        let ok = SettingRange::U32 {
            minimum: 50,
            maximum: 150,
            step: 5,
        };
        assert_eq!(
            SettingRange::from_wire(SettingKind::U32, ok.to_wire()),
            Some(ok)
        );
        assert!(ok.contains(SettingValue::U32(150)));
        assert!(!ok.contains(SettingValue::U32(151)));
        assert!(!ok.contains(SettingValue::Enum(100)));
        assert_eq!(
            SettingRange::from_wire(SettingKind::U32, [150, 50, 5]),
            None
        );
        assert_eq!(SettingRange::from_wire(SettingKind::U32, [1, 2, 0]), None);
        assert_eq!(SettingRange::from_wire(SettingKind::Enum, [0, 0, 0]), None);
        assert_eq!(SettingRange::from_wire(SettingKind::Enum, [3, 1, 0]), None);
        assert_eq!(SettingRange::from_wire(SettingKind::Bool, [1, 0, 0]), None);
    }

    #[test]
    fn outcomes_need_a_reason_only_when_rejected() {
        for outcome in [
            SettingOutcome::Applied,
            SettingOutcome::Rejected(RejectReason::Conflict),
            SettingOutcome::RestartsStream,
            SettingOutcome::Unsupported,
            SettingOutcome::Stale,
            SettingOutcome::NextLaunch,
        ] {
            let [code, reason] = outcome.to_wire();
            assert_eq!(SettingOutcome::from_wire(code, reason), Some(outcome));
        }
        assert_eq!(SettingOutcome::from_wire(1, 0), None);
        assert_eq!(SettingOutcome::from_wire(0, 2), None);
        assert_eq!(SettingOutcome::from_wire(6, 0), None);
    }
}
