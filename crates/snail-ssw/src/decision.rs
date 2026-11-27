//! Per-refresh synthesis rules of RFC-0007 §4.1 and the headset counters
//! that feed `SswTelemetry`.

use crate::pacing::SswMode;

/// The real frame currently on screen (the last one presented).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PresentedFrame {
    /// Its `FrameId`.
    pub frame_id: u64,
    /// The real frame presented before it, if any.
    pub previous_real_frame_id: Option<u64>,
    /// `render_pose_time` in the headset clock.
    pub render_pose_time_ns: u64,
    /// `FrameMetadata::config_revision`.
    pub config_revision: u32,
    /// `FrameMetadata::reference_space_generation`.
    pub reference_space_generation: u32,
    /// `FrameFlags::KEYFRAME`.
    pub keyframe: bool,
    /// `FrameFlags::CONFIG_CHANGED`.
    pub config_changed: bool,
}

/// What the headset knows about a received, complete motion field.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FieldInfo {
    /// Frame the field belongs to.
    pub frame_id: u64,
    /// Frame it measures motion from.
    pub prev_frame_id: u64,
    /// Configuration revision of the field.
    pub config_revision: u32,
    /// `SCENE_CUT` flag.
    pub scene_cut: bool,
    /// Source interval in nanoseconds.
    pub source_interval_ns: u32,
}

/// Inputs for one display refresh.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RefreshContext {
    /// Active mode.
    pub mode: SswMode,
    /// A newer real frame is decoded and ready for this refresh.
    pub new_real_frame_ready: bool,
    /// Frame on screen, if any.
    pub presented: Option<PresentedFrame>,
    /// Field for the frame on screen, if complete.
    pub field: Option<FieldInfo>,
    /// Current stream configuration revision.
    pub current_config_revision: u32,
    /// Current reference-space generation.
    pub current_reference_space_generation: u32,
    /// `predicted_display_time` of this refresh, headset clock.
    pub predicted_display_time_ns: u64,
}

/// Outcome for one refresh.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Decision {
    /// Present the new real frame.
    PresentReal,
    /// Mesh-warp the frame on screen by `ratio` source intervals.
    Synthesize {
        /// `r` of RFC-0007 §1, in `(0, 1]`.
        ratio: f32,
    },
    /// Re-submit the frame on screen (runtime ATW only), as before SSW.
    Repeat(SkipReason),
}

/// Why a refresh repeats instead of synthesizing.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SkipReason {
    /// Mode is `off`.
    Disabled,
    /// Nothing has been presented yet.
    NothingPresented,
    /// No complete field for the frame on screen.
    NoField,
    /// The field measures motion from a frame other than the previous real one.
    PrevMismatch,
    /// `SCENE_CUT`.
    SceneCut,
    /// The frame on screen is a keyframe.
    Keyframe,
    /// The frame on screen changes the codec configuration.
    ConfigChanged,
    /// Field, frame and stream configuration revisions disagree.
    Revision,
    /// Recentering changed the reference space.
    ReferenceSpace,
    /// `r` would be outside `(0, 1]`.
    Ratio,
}

/// Telemetry counter a skip reason is reported under (RFC-0007 §2.2).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SkipBucket {
    /// `skip_no_field`.
    NoField,
    /// `skip_scene_cut`.
    SceneCut,
    /// `skip_revision` (keyframes, config changes, revisions, recentering).
    Revision,
    /// `skip_ratio`.
    Ratio,
    /// `skip_prev_mismatch`.
    PrevMismatch,
}

impl SkipReason {
    /// Counter bucket; `None` for reasons that are not failures.
    pub const fn bucket(self) -> Option<SkipBucket> {
        match self {
            Self::Disabled | Self::NothingPresented => None,
            Self::NoField => Some(SkipBucket::NoField),
            Self::PrevMismatch => Some(SkipBucket::PrevMismatch),
            Self::SceneCut => Some(SkipBucket::SceneCut),
            Self::Keyframe | Self::ConfigChanged | Self::Revision | Self::ReferenceSpace => {
                Some(SkipBucket::Revision)
            }
            Self::Ratio => Some(SkipBucket::Ratio),
        }
    }
}

/// Tolerance on `r ≤ 1` for display-time jitter.
const RATIO_EPSILON: f64 = 0.02;

/// Applies RFC-0007 §4.1.
pub fn decide(ctx: &RefreshContext) -> Decision {
    if ctx.new_real_frame_ready {
        return Decision::PresentReal;
    }
    if ctx.mode == SswMode::Off {
        return Decision::Repeat(SkipReason::Disabled);
    }
    let Some(frame) = ctx.presented else {
        return Decision::Repeat(SkipReason::NothingPresented);
    };
    let Some(field) = ctx.field.filter(|f| f.frame_id == frame.frame_id) else {
        return Decision::Repeat(SkipReason::NoField);
    };
    if frame.previous_real_frame_id != Some(field.prev_frame_id) {
        return Decision::Repeat(SkipReason::PrevMismatch);
    }
    if field.scene_cut {
        return Decision::Repeat(SkipReason::SceneCut);
    }
    if frame.keyframe {
        return Decision::Repeat(SkipReason::Keyframe);
    }
    if frame.config_changed {
        return Decision::Repeat(SkipReason::ConfigChanged);
    }
    if field.config_revision != frame.config_revision
        || frame.config_revision != ctx.current_config_revision
    {
        return Decision::Repeat(SkipReason::Revision);
    }
    if frame.reference_space_generation != ctx.current_reference_space_generation {
        return Decision::Repeat(SkipReason::ReferenceSpace);
    }
    match extrapolation_ratio(
        ctx.predicted_display_time_ns,
        frame.render_pose_time_ns,
        field.source_interval_ns,
    ) {
        Some(ratio) => Decision::Synthesize { ratio },
        None => Decision::Repeat(SkipReason::Ratio),
    }
}

/// `r = (t_display − t_render) / interval`, or `None` outside `(0, 1]`
/// (with a small tolerance above 1, clamped to 1).
pub fn extrapolation_ratio(display_ns: u64, render_ns: u64, interval_ns: u32) -> Option<f32> {
    if interval_ns == 0 || display_ns <= render_ns {
        return None;
    }
    let r = (display_ns - render_ns) as f64 / f64::from(interval_ns);
    (r <= 1.0 + RATIO_EPSILON).then_some(r.min(1.0) as f32)
}

/// Cumulative headset counters, in `SswTelemetry` order (saturating).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct SswCounters {
    /// Synthesized refreshes.
    pub synth_frames: u32,
    /// Refreshes with a new real frame.
    pub real_frames: u32,
    /// See [`SkipBucket::NoField`].
    pub skip_no_field: u32,
    /// See [`SkipBucket::SceneCut`].
    pub skip_scene_cut: u32,
    /// See [`SkipBucket::Revision`].
    pub skip_revision: u32,
    /// See [`SkipBucket::Ratio`].
    pub skip_ratio: u32,
    /// See [`SkipBucket::PrevMismatch`].
    pub skip_prev_mismatch: u32,
    /// Fields completed after their frame was no longer on screen.
    pub late_field: u32,
    /// Chunks rejected by validation or assembly.
    pub chunks_rejected: u32,
}

impl SswCounters {
    /// Counts one refresh decision.
    pub fn record(&mut self, decision: Decision) {
        let slot = match decision {
            Decision::PresentReal => &mut self.real_frames,
            Decision::Synthesize { .. } => &mut self.synth_frames,
            Decision::Repeat(reason) => match reason.bucket() {
                None => return,
                Some(SkipBucket::NoField) => &mut self.skip_no_field,
                Some(SkipBucket::SceneCut) => &mut self.skip_scene_cut,
                Some(SkipBucket::Revision) => &mut self.skip_revision,
                Some(SkipBucket::Ratio) => &mut self.skip_ratio,
                Some(SkipBucket::PrevMismatch) => &mut self.skip_prev_mismatch,
            },
        };
        *slot = slot.saturating_add(1);
    }

    /// Counts a field that completed too late.
    pub fn note_late_field(&mut self) {
        self.late_field = self.late_field.saturating_add(1);
    }

    /// Counts a rejected chunk.
    pub fn note_chunk_rejected(&mut self) {
        self.chunks_rejected = self.chunks_rejected.saturating_add(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const INTERVAL: u32 = 27_777_778; // 36 Hz real frames

    fn ctx() -> RefreshContext {
        RefreshContext {
            mode: SswMode::Auto,
            new_real_frame_ready: false,
            presented: Some(PresentedFrame {
                frame_id: 10,
                previous_real_frame_id: Some(9),
                render_pose_time_ns: 1_000_000_000,
                config_revision: 3,
                reference_space_generation: 1,
                keyframe: false,
                config_changed: false,
            }),
            field: Some(FieldInfo {
                frame_id: 10,
                prev_frame_id: 9,
                config_revision: 3,
                scene_cut: false,
                source_interval_ns: INTERVAL,
            }),
            current_config_revision: 3,
            current_reference_space_generation: 1,
            predicted_display_time_ns: 1_000_000_000 + 13_888_889,
        }
    }

    fn with(f: impl FnOnce(&mut RefreshContext)) -> Decision {
        let mut c = ctx();
        f(&mut c);
        decide(&c)
    }

    #[test]
    fn half_rate_synthesizes_half_a_step() {
        match decide(&ctx()) {
            Decision::Synthesize { ratio } => assert!((ratio - 0.5).abs() < 1e-3),
            other => panic!("{other:?}"),
        }
        // A third of the rate: two synthetic refreshes at r = 1/3 and 2/3.
        let third = with(|c| {
            c.field.as_mut().unwrap().source_interval_ns = 41_666_667;
            c.predicted_display_time_ns = 1_000_000_000 + 27_777_778;
        });
        assert!(
            matches!(third, Decision::Synthesize { ratio } if (ratio - 2.0 / 3.0).abs() < 1e-3)
        );
    }

    #[test]
    fn every_skip_rule() {
        assert_eq!(
            with(|c| c.new_real_frame_ready = true),
            Decision::PresentReal
        );
        assert_eq!(
            with(|c| c.mode = SswMode::Off),
            Decision::Repeat(SkipReason::Disabled)
        );
        assert_eq!(
            with(|c| c.presented = None),
            Decision::Repeat(SkipReason::NothingPresented)
        );
        assert_eq!(
            with(|c| c.field = None),
            Decision::Repeat(SkipReason::NoField)
        );
        assert_eq!(
            with(|c| c.field.as_mut().unwrap().frame_id = 9),
            Decision::Repeat(SkipReason::NoField)
        );
        assert_eq!(
            with(|c| c.field.as_mut().unwrap().prev_frame_id = 8),
            Decision::Repeat(SkipReason::PrevMismatch)
        );
        assert_eq!(
            with(|c| c.presented.as_mut().unwrap().previous_real_frame_id = None),
            Decision::Repeat(SkipReason::PrevMismatch)
        );
        assert_eq!(
            with(|c| c.field.as_mut().unwrap().scene_cut = true),
            Decision::Repeat(SkipReason::SceneCut)
        );
        assert_eq!(
            with(|c| c.presented.as_mut().unwrap().keyframe = true),
            Decision::Repeat(SkipReason::Keyframe)
        );
        assert_eq!(
            with(|c| c.presented.as_mut().unwrap().config_changed = true),
            Decision::Repeat(SkipReason::ConfigChanged)
        );
        assert_eq!(
            with(|c| c.field.as_mut().unwrap().config_revision = 2),
            Decision::Repeat(SkipReason::Revision)
        );
        assert_eq!(
            with(|c| c.current_config_revision = 4),
            Decision::Repeat(SkipReason::Revision)
        );
        assert_eq!(
            with(|c| c.current_reference_space_generation = 2),
            Decision::Repeat(SkipReason::ReferenceSpace)
        );
        assert_eq!(
            with(|c| c.predicted_display_time_ns = 1_000_000_000),
            Decision::Repeat(SkipReason::Ratio)
        );
        assert_eq!(
            with(|c| c.predicted_display_time_ns = 1_000_000_000 + 2 * u64::from(INTERVAL)),
            Decision::Repeat(SkipReason::Ratio)
        );
        // `locked_half` and `adaptive` follow the same rules as `auto`.
        assert!(matches!(
            with(|c| c.mode = SswMode::LockedHalf),
            Decision::Synthesize { .. }
        ));
        assert!(matches!(
            with(|c| c.mode = SswMode::Adaptive),
            Decision::Synthesize { .. }
        ));
    }

    #[test]
    fn ratio_tolerates_jitter_and_rejects_bad_intervals() {
        assert_eq!(extrapolation_ratio(110, 100, 10), Some(1.0));
        assert_eq!(extrapolation_ratio(1_010_000, 0, 1_000_000), Some(1.0));
        assert_eq!(extrapolation_ratio(1_030_000, 0, 1_000_000), None);
        assert_eq!(extrapolation_ratio(110, 100, 0), None);
        assert_eq!(extrapolation_ratio(90, 100, 10), None);
    }

    #[test]
    fn counters_follow_telemetry_buckets() {
        let mut counters = SswCounters::default();
        counters.record(Decision::PresentReal);
        counters.record(Decision::Synthesize { ratio: 0.5 });
        counters.record(Decision::Repeat(SkipReason::Disabled));
        counters.record(Decision::Repeat(SkipReason::Keyframe));
        counters.record(Decision::Repeat(SkipReason::ReferenceSpace));
        counters.record(Decision::Repeat(SkipReason::NoField));
        counters.note_late_field();
        counters.note_chunk_rejected();
        assert_eq!(
            counters,
            SswCounters {
                synth_frames: 1,
                real_frames: 1,
                skip_no_field: 1,
                skip_revision: 2,
                late_field: 1,
                chunks_rejected: 1,
                ..SswCounters::default()
            }
        );
        let mut full = SswCounters {
            real_frames: u32::MAX,
            ..SswCounters::default()
        };
        full.record(Decision::PresentReal);
        assert_eq!(full.real_frames, u32::MAX);
    }
}
