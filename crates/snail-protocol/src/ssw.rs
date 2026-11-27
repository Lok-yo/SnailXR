//! v0.8 synchronous spacewarp values carried by `MotionFieldChunk` and the
//! settings 15–17 (RFC-0007, capability `SSW_V1`).
//!
//! This crate validates chunk headers and sizes only. Decompressing and
//! interpreting the motion field belongs to `snail-ssw`.

use crate::settings::SettingRange;
use crate::wire::MAX_MOTION_FIELD_DECODED;

/// Processing bits of a motion field.
///
/// [`Self::HEAD_COMPENSATED`] is mandatory in v1 and [`Self::HAS_DISPARITY`]
/// is reserved: a v0.8 chunk without the first, or with the second, is
/// rejected. Unknown bits are rejected.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
#[repr(transparent)]
pub struct MotionFieldFlags(u8);

impl MotionFieldFlags {
    /// No flags.
    pub const NONE: Self = Self(0);
    /// The previous frame was warped to this frame's render pose before
    /// estimation, so vectors describe scene motion only. Mandatory in v1.
    pub const HEAD_COMPENSATED: Self = Self(1 << 0);
    /// The frame starts a new scene; the headset must not synthesize from it.
    pub const SCENE_CUT: Self = Self(1 << 1);
    /// Reserved for stereo disparity (PR-10); must be zero in v0.8.
    pub const HAS_DISPARITY: Self = Self(1 << 2);

    pub(crate) const KNOWN_BITS: u8 = (1 << 3) - 1;

    /// Creates flags only when all bits are defined through v0.8.
    pub const fn from_bits(bits: u8) -> Option<Self> {
        if bits & !Self::KNOWN_BITS == 0 {
            Some(Self(bits))
        } else {
            None
        }
    }

    /// Returns the wire bits.
    pub const fn bits(self) -> u8 {
        self.0
    }

    /// Combines flags.
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    /// Returns whether all bits from `required` are present.
    pub const fn contains(self, required: Self) -> bool {
        self.0 & required.0 == required.0
    }

    /// Whether a v0.8 sender may emit these flags: `HEAD_COMPENSATED` set and
    /// `HAS_DISPARITY` clear.
    pub(crate) const fn is_valid_v1(self) -> bool {
        self.contains(Self::HEAD_COMPENSATED) && self.0 & Self::HAS_DISPARITY.0 == 0
    }
}

/// How the payload bytes of a motion field are compressed.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
#[repr(u8)]
pub enum MotionFieldEncoding {
    /// The decoded field itself; `payload_total` equals its decoded size.
    Raw = 0,
    /// Horizontal delta on the vector section, then zero-run tokens (v1).
    DeltaZeroRun = 1,
}

impl MotionFieldEncoding {
    pub(crate) const fn from_wire(value: u8) -> Option<Self> {
        match value {
            0 => Some(Self::Raw),
            1 => Some(Self::DeltaZeroRun),
            _ => None,
        }
    }
}

/// Exact decompressed size of a motion field: `2B + ceil(B / 4)` bytes with
/// `B = eyes * grid_w * grid_h` (one `(dx, dy)` pair and two confidence bits
/// per block).
///
/// Does not apply [`MAX_MOTION_FIELD_DECODED`]; see
/// [`motion_field_decoded_len_checked`].
pub const fn motion_field_decoded_len(eyes: u8, grid_w: u8, grid_h: u8) -> usize {
    let blocks = eyes as usize * grid_w as usize * grid_h as usize;
    2 * blocks + blocks.div_ceil(4)
}

/// [`motion_field_decoded_len`], or `None` when it is zero or exceeds
/// [`MAX_MOTION_FIELD_DECODED`].
pub const fn motion_field_decoded_len_checked(eyes: u8, grid_w: u8, grid_h: u8) -> Option<usize> {
    let len = motion_field_decoded_len(eyes, grid_w, grid_h);
    if len == 0 || len > MAX_MOTION_FIELD_DECODED {
        None
    } else {
        Some(len)
    }
}

/// Range of setting 15, SSW mode: 0 off, 1 auto, 2 locked half, 3 adaptive.
pub const SSW_MODE_RANGE: SettingRange = SettingRange::Enum { options: 4 };

/// Range of setting 16, SSW motion budget: 250–8,000 kbps in steps of 250.
pub const SSW_MOTION_BUDGET_RANGE: SettingRange = SettingRange::U32 {
    minimum: 250,
    maximum: 8_000,
    step: 250,
};

/// Default of setting 16, SSW motion budget, in kbps.
pub const SSW_MOTION_BUDGET_DEFAULT_KBPS: u32 = 2_000;

/// Range of setting 17, SSW estimator: 0 PC, 1 headset (reserved, PR-12).
pub const SSW_ESTIMATOR_RANGE: SettingRange = SettingRange::Enum { options: 2 };

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::SettingValue;

    #[test]
    fn decoded_len_matches_the_rfc_examples() {
        // 1280x1440 per eye, 16 px blocks: 80x90 blocks per eye.
        assert_eq!(motion_field_decoded_len(2, 80, 90), 32_400);
        // 1832x1920 per eye, 16 px blocks: 115x120 blocks per eye.
        assert_eq!(motion_field_decoded_len(2, 115, 120), 62_100);
        assert_eq!(motion_field_decoded_len(2, 1, 1), 5);
        assert_eq!(motion_field_decoded_len(1, 1, 1), 3);
        assert_eq!(motion_field_decoded_len_checked(2, 115, 120), Some(62_100));
        assert_eq!(motion_field_decoded_len_checked(2, 160, 160), None);
        assert_eq!(motion_field_decoded_len_checked(2, 0, 10), None);
        assert_eq!(
            motion_field_decoded_len(2, 160, 160),
            2 * 51_200 + 12_800,
            "the largest grid cannot overflow"
        );
    }

    #[test]
    fn flags_reject_unknown_bits_and_need_head_compensation() {
        assert_eq!(MotionFieldFlags::from_bits(1 << 3), None);
        let head = MotionFieldFlags::HEAD_COMPENSATED;
        assert!(head.is_valid_v1());
        assert!(head.union(MotionFieldFlags::SCENE_CUT).is_valid_v1());
        assert!(!MotionFieldFlags::SCENE_CUT.is_valid_v1());
        assert!(!head.union(MotionFieldFlags::HAS_DISPARITY).is_valid_v1());
    }

    #[test]
    fn setting_ranges_hold_their_defaults() {
        assert!(SSW_MODE_RANGE.is_valid() && SSW_MODE_RANGE.contains(SettingValue::Enum(3)));
        assert!(!SSW_MODE_RANGE.contains(SettingValue::Enum(4)));
        assert!(SSW_MOTION_BUDGET_RANGE.is_valid());
        assert!(SSW_MOTION_BUDGET_RANGE.contains(SettingValue::U32(SSW_MOTION_BUDGET_DEFAULT_KBPS)));
        assert!(!SSW_MOTION_BUDGET_RANGE.contains(SettingValue::U32(8_250)));
        assert!(
            SSW_ESTIMATOR_RANGE.is_valid() && !SSW_ESTIMATOR_RANGE.contains(SettingValue::Enum(2))
        );
    }
}
