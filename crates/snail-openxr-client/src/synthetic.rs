//! Pure fixed-size visual plan for the M7 synthetic presentation probe.

use snail_core::{FrameId, TimestampNs};

pub(crate) const NORMALIZED_EXTENT: u16 = 1_024;
const CHECKER_AXIS: u16 = 8;
const CHECKER_RECTS: usize = 32;
const MARKER_BITS: usize = 16;
const PATTERN_RECTS: usize = CHECKER_RECTS + 1 + MARKER_BITS * 2;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum PatternColor {
    Checker,
    MovingMarker,
    FrameBitZero,
    FrameBitOne,
    TimeBitZero,
    TimeBitOne,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct PatternRect {
    pub(crate) x: u16,
    pub(crate) y: u16,
    pub(crate) width: u16,
    pub(crate) height: u16,
    pub(crate) color: PatternColor,
}

impl PatternRect {
    const EMPTY: Self = Self {
        x: 0,
        y: 0,
        width: 1,
        height: 1,
        color: PatternColor::Checker,
    };

    fn is_in_bounds(self) -> bool {
        self.width != 0
            && self.height != 0
            && self.x.saturating_add(self.width) <= NORMALIZED_EXTENT
            && self.y.saturating_add(self.height) <= NORMALIZED_EXTENT
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SyntheticFrame {
    pub frame_id: FrameId,
    pub source_time: TimestampNs,
}

impl SyntheticFrame {
    pub const fn new(frame_id: FrameId, source_time: TimestampNs) -> Self {
        Self {
            frame_id,
            source_time,
        }
    }
}

/// Times of one renderable OpenXR frame boundary, both in the headset clock.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FrameSelectionTime {
    /// When the selection runs (after `xrWaitFrame`).
    pub now: TimestampNs,
    /// `predicted_display_time` of this refresh, when it converts.
    pub predicted_display: Option<TimestampNs>,
    /// Current OpenXR reference-space generation (increments on recenter).
    pub reference_space_generation: u32,
}

/// Synchronous spacewarp for one refresh (SSW plan PR-8, RFC-0007): instead
/// of blitting the decoded frame again, mesh-warp it by `ratio` source
/// intervals along `field`.
#[derive(Clone, Debug)]
pub struct SswWarp {
    /// Motion field of the decoded frame on screen.
    pub field: std::sync::Arc<snail_ssw::MotionField>,
    /// `r` of RFC-0007 §1, in `(0, 1]`.
    pub ratio: f32,
    /// Receives the GPU time of earlier warps, in µs (`u32::MAX` = none yet).
    pub gpu_us: std::sync::Arc<std::sync::atomic::AtomicU32>,
}

impl PartialEq for SswWarp {
    fn eq(&self, other: &Self) -> bool {
        std::sync::Arc::ptr_eq(&self.field, &other.field)
            && self.ratio == other.ratio
            && std::sync::Arc::ptr_eq(&self.gpu_us, &other.gpu_us)
    }
}

/// Application-owned selection at one renderable OpenXR frame boundary.
#[derive(Clone, Debug, PartialEq)]
pub enum SyntheticFrameInput {
    /// Present this newly completed remote identity.
    Remote(SyntheticFrame),
    /// No newer identity is available; reuse the last remote pattern.
    ReuseRemote,
    /// Present the newest completed hardware-decoded remote texture, warped
    /// when `warp` is set (the same frame as the previous refresh).
    DecodedRemote {
        frame_id: u64,
        warp: Option<SswWarp>,
    },
    /// No remote stream generation is active; use the local diagnostic source.
    Local,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct SyntheticPattern {
    frame: SyntheticFrame,
    rects: [PatternRect; PATTERN_RECTS],
}

impl SyntheticPattern {
    pub(crate) fn new(frame: SyntheticFrame) -> Self {
        let mut rects = [PatternRect::EMPTY; PATTERN_RECTS];
        let checker_cell = NORMALIZED_EXTENT / CHECKER_AXIS;
        let mut next = 0;

        for row in 0..CHECKER_AXIS {
            for column in 0..CHECKER_AXIS {
                if (row + column) % 2 == 0 {
                    rects[next] = PatternRect {
                        x: column * checker_cell,
                        y: row * checker_cell,
                        width: checker_cell,
                        height: checker_cell,
                        color: PatternColor::Checker,
                    };
                    next += 1;
                }
            }
        }

        let moving_width = NORMALIZED_EXTENT / 8;
        let moving_range = NORMALIZED_EXTENT - moving_width;
        rects[next] = PatternRect {
            x: (frame.frame_id.get() % u64::from(moving_range + 1)) as u16,
            y: (NORMALIZED_EXTENT - moving_width) / 2,
            width: moving_width,
            height: moving_width,
            color: PatternColor::MovingMarker,
        };
        next += 1;

        let marker_width = NORMALIZED_EXTENT / MARKER_BITS as u16;
        let marker_height = NORMALIZED_EXTENT / 20;
        let frame_bits = frame.frame_id.get();
        for bit in 0..MARKER_BITS {
            rects[next] = PatternRect {
                x: bit as u16 * marker_width,
                y: 0,
                width: marker_width,
                height: marker_height,
                color: if frame_bits & (1_u64 << bit) == 0 {
                    PatternColor::FrameBitZero
                } else {
                    PatternColor::FrameBitOne
                },
            };
            next += 1;
        }

        let time_bits = frame.source_time.as_nanos() / 1_000_000;
        for bit in 0..MARKER_BITS {
            rects[next] = PatternRect {
                x: bit as u16 * marker_width,
                y: NORMALIZED_EXTENT - marker_height,
                width: marker_width,
                height: marker_height,
                color: if time_bits & (1_u64 << bit) == 0 {
                    PatternColor::TimeBitZero
                } else {
                    PatternColor::TimeBitOne
                },
            };
            next += 1;
        }

        debug_assert_eq!(next, PATTERN_RECTS);
        debug_assert!(rects.iter().copied().all(PatternRect::is_in_bounds));
        Self { frame, rects }
    }

    pub(crate) fn rects(&self) -> &[PatternRect] {
        &self.rects
    }
}

#[cfg(test)]
mod tests {
    use snail_core::{ClockDomain, FrameId, TimestampNs};

    use super::{
        PatternColor, SyntheticFrame, SyntheticPattern, CHECKER_RECTS, MARKER_BITS,
        NORMALIZED_EXTENT, PATTERN_RECTS,
    };

    fn pattern(frame: u64, milliseconds: u64) -> SyntheticPattern {
        SyntheticPattern::new(SyntheticFrame::new(
            FrameId::new(frame),
            TimestampNs::new(ClockDomain::Pc, milliseconds * 1_000_000),
        ))
    }

    #[test]
    fn plan_is_fixed_size_and_every_rectangle_is_bounded() {
        let plan = pattern(900, 65_535);
        assert_eq!(plan.rects().len(), PATTERN_RECTS);
        assert!(plan.rects().iter().all(|rect| {
            rect.width > 0
                && rect.height > 0
                && rect.x + rect.width <= NORMALIZED_EXTENT
                && rect.y + rect.height <= NORMALIZED_EXTENT
        }));
        assert_eq!(
            plan.rects()
                .iter()
                .filter(|rect| rect.color == PatternColor::Checker)
                .count(),
            CHECKER_RECTS
        );
    }

    #[test]
    fn frame_identity_controls_motion_and_visible_frame_bits() {
        let first = pattern(0, 7);
        let second = pattern(1, 7);
        assert_ne!(first.rects()[CHECKER_RECTS], second.rects()[CHECKER_RECTS]);
        let frame_marker = CHECKER_RECTS + 1;
        assert_eq!(
            first.rects()[frame_marker].color,
            PatternColor::FrameBitZero
        );
        assert_eq!(
            second.rects()[frame_marker].color,
            PatternColor::FrameBitOne
        );
        assert_eq!(first.frame.frame_id, FrameId::new(0));
        assert_eq!(second.frame.frame_id, FrameId::new(1));
    }

    #[test]
    fn source_time_changes_only_the_bottom_marker_bits() {
        let first = pattern(55, 0);
        let second = pattern(55, 1);
        let time_marker = CHECKER_RECTS + 1 + MARKER_BITS;

        assert_eq!(
            &first.rects()[..time_marker],
            &second.rects()[..time_marker]
        );
        assert_ne!(
            &first.rects()[time_marker..],
            &second.rects()[time_marker..]
        );
        assert_eq!(second.frame.source_time.as_nanos(), 1_000_000);
    }
}
