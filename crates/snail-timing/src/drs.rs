//! Automatic Dynamic Resolution Scaling (Auto-DRS) with hysteresis, cooldown,
//! and coupled sampling/sharpening recommendations.
//!
//! Adapted from SnailXR's M4-G windowed feedback controller (`network-lab`)
//! to frame-budget / GPU render-time control on `snail-timing`.

use crate::DeadlineStatus;

/// Maximum frames retained in one Auto-DRS evaluation window.
pub const MAX_DRS_WINDOW_FRAMES: usize = 120;
/// Lower scale limit in per-mille (50% = 500‰).
pub const MIN_RENDER_SCALE_MILLE: u16 = 500;
/// Upper scale limit in per-mille (150% = 1500‰).
pub const MAX_RENDER_SCALE_MILLE: u16 = 1_500;

/// Validated render resolution scale factor in per-mille (`1_000` = 100%).
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct RenderScaleMille(u16);

impl RenderScaleMille {
    /// Native 100% scale (`1_000`‰).
    pub const NATIVE: Self = Self(1_000);

    /// Creates a scale inside [`MIN_RENDER_SCALE_MILLE`]..=[`MAX_RENDER_SCALE_MILLE`].
    pub const fn new(value: u16) -> Result<Self, AutoDrsError> {
        if value < MIN_RENDER_SCALE_MILLE || value > MAX_RENDER_SCALE_MILLE {
            return Err(AutoDrsError::ScaleOutOfRange);
        }
        Ok(Self(value))
    }

    /// Creates a scale from a whole percentage (e.g., `70` -> `700`‰).
    pub const fn from_percent(percent: u16) -> Result<Self, AutoDrsError> {
        let Some(mille) = percent.checked_mul(10) else {
            return Err(AutoDrsError::ScaleOutOfRange);
        };
        Self::new(mille)
    }

    /// Returns the raw per-mille scale value.
    pub const fn get(self) -> u16 {
        self.0
    }

    /// Scales `base_width` and `base_height`, snapping each axis to `alignment`.
    ///
    /// Minimum alignment is clamped to `2` pixels so I420/NV12 chroma planes
    /// stay valid.
    pub const fn apply_to_dimensions(
        self,
        base_width: u32,
        base_height: u32,
        alignment: u32,
    ) -> (u32, u32) {
        let align = if alignment < 2 { 2 } else { alignment };
        let scaled_w = (((base_width as u64) * (self.0 as u64)) + 500) / 1_000;
        let scaled_h = (((base_height as u64) * (self.0 as u64)) + 500) / 1_000;
        (
            snap_dimension(scaled_w as u32, align),
            snap_dimension(scaled_h as u32, align),
        )
    }
}

const fn snap_dimension(value: u32, alignment: u32) -> u32 {
    let rounded = (value / alignment) * alignment;
    if rounded < alignment {
        alignment
    } else {
        rounded
    }
}

/// Recommended spatial resampling + sharpening filter for the active DRS scale.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SamplingFilter {
    /// Native or supersampled (`>= 1000`‰): no upscaling needed.
    Bypass,
    /// Mild reduction (`850..=999`‰): bilinear resample + subtle CAS.
    BilinearCas,
    /// Moderate reduction (`650..=849`‰): Lanczos-2 resample + medium CAS.
    Lanczos2Cas,
    /// Aggressive reduction (`< 650`‰): edge-adaptive upscale + strong CAS.
    EdgeAdaptiveCas,
}

impl SamplingFilter {
    /// Stable lowercase identifier for logs and telemetry.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Bypass => "bypass",
            Self::BilinearCas => "bilinear_cas",
            Self::Lanczos2Cas => "lanczos2_cas",
            Self::EdgeAdaptiveCas => "edge_adaptive_cas",
        }
    }
}

/// Compensating sampling & sharpening hint derived from [`RenderScaleMille`].
///
/// Couples resolution drops with Contrast Adaptive Sharpening (CAS) and a mild
/// negative texture LoD bias hint so detail loss is less noticeable in VR.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SamplingRecommendation {
    /// Recommended spatial resampling filter.
    pub filter: SamplingFilter,
    /// CAS sharpening strength in per-mille (`0..=800`).
    pub sharpness_mille: u16,
    /// Recommended negative texture LoD bias in milli-LoD (`-650..=0`).
    pub mip_lod_bias_mille: i16,
}

impl SamplingRecommendation {
    /// Computes deterministic sampling guidance from the active render scale.
    pub const fn from_scale(scale: RenderScaleMille) -> Self {
        let s = scale.get();
        if s >= 1_000 {
            return Self {
                filter: SamplingFilter::Bypass,
                sharpness_mille: 0,
                mip_lod_bias_mille: 0,
            };
        }
        let drop = 1_000_u16 - s;
        // 850‰ -> 225 sharpness; 700‰ -> 450; 500‰ -> 750 (clamped at 800).
        let raw_sharp = ((drop as u32) * 3) / 2;
        let sharpness_mille = if raw_sharp > 800 {
            800
        } else {
            raw_sharp as u16
        };
        let raw_bias = -(((drop as i32) * 13) / 10);
        let mip_lod_bias_mille = if raw_bias < -650 {
            -650
        } else {
            raw_bias as i16
        };

        let filter = if s >= 850 {
            SamplingFilter::BilinearCas
        } else if s >= 650 {
            SamplingFilter::Lanczos2Cas
        } else {
            SamplingFilter::EdgeAdaptiveCas
        };

        Self {
            filter,
            sharpness_mille,
            mip_lod_bias_mille,
        }
    }
}

/// Bounded configuration for [`AutoDrsController`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AutoDrsConfig {
    /// Target frame period in nanoseconds (e.g., 11_111_111 ns at 90 Hz).
    pub frame_budget_ns: u64,
    /// Number of frames aggregated per evaluation window (`4..=120`).
    pub window_frames: usize,
    /// Minimum allowed scale.
    pub min_scale: RenderScaleMille,
    /// Maximum allowed scale.
    pub max_scale: RenderScaleMille,
    /// Starting scale for new sessions.
    pub initial_scale: RenderScaleMille,
    /// Scale decrement per overload response (in per-mille, e.g., `150` = -15%).
    pub step_down_mille: u16,
    /// Scale increment per headroom recovery (in per-mille, e.g., `50` = +5%).
    pub step_up_mille: u16,
    /// Window p95 budget utilization threshold (`ppm`) that triggers overload.
    pub high_watermark_ppm: u64,
    /// Window p95 budget utilization threshold (`ppm`) indicating headroom.
    pub low_watermark_ppm: u64,
    /// Minimum missed-deadline frames in one window to classify as overloaded.
    pub overload_late_frames: u32,
    /// Consecutive overloaded windows before lowering scale (fast reaction).
    pub overload_windows_required: u32,
    /// Consecutive under-budget windows before raising scale (slow recovery).
    pub headroom_windows_required: u32,
    /// Evaluation windows to hold after any scale transition.
    pub cooldown_windows: u32,
}

impl AutoDrsConfig {
    /// Pragmatic defaults derived from a headset/stream refresh rate in mHz.
    pub fn for_refresh_rate_millihz(refresh_rate_millihz: u32) -> Result<Self, AutoDrsError> {
        if refresh_rate_millihz == 0 {
            return Err(AutoDrsError::ZeroFrameBudget);
        }
        let frame_budget_ns = 1_000_000_000_000_u64 / u64::from(refresh_rate_millihz);
        Ok(Self {
            frame_budget_ns,
            window_frames: 30,
            min_scale: RenderScaleMille(500),
            max_scale: RenderScaleMille(1_000),
            initial_scale: RenderScaleMille(1_000),
            step_down_mille: 150,
            step_up_mille: 50,
            high_watermark_ppm: 880_000,
            low_watermark_ppm: 650_000,
            overload_late_frames: 2,
            overload_windows_required: 2,
            headroom_windows_required: 4,
            cooldown_windows: 3,
        })
    }

    /// Validates bounds, watermarks, and streak invariants.
    pub fn validate(self) -> Result<Self, AutoDrsError> {
        if self.frame_budget_ns == 0 {
            return Err(AutoDrsError::ZeroFrameBudget);
        }
        if self.window_frames < 4 || self.window_frames > MAX_DRS_WINDOW_FRAMES {
            return Err(AutoDrsError::InvalidWindowFrames);
        }
        if self.min_scale > self.max_scale {
            return Err(AutoDrsError::InvertedScaleBounds);
        }
        if self.initial_scale < self.min_scale || self.initial_scale > self.max_scale {
            return Err(AutoDrsError::InitialScaleOutOfBounds);
        }
        if self.step_down_mille == 0 || self.step_up_mille == 0 {
            return Err(AutoDrsError::ZeroScaleStep);
        }
        if self.low_watermark_ppm >= self.high_watermark_ppm {
            return Err(AutoDrsError::InvertedWatermarks);
        }
        if self.overload_windows_required == 0 || self.headroom_windows_required == 0 {
            return Err(AutoDrsError::ZeroStreakRequirement);
        }
        Ok(self)
    }
}

/// One frame's work measurement against the active frame budget.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DrsBudgetSample {
    /// Measured GPU render / encode work duration in nanoseconds.
    pub work_ns: u64,
    /// Whether this frame missed or is projected to miss its presentation deadline.
    pub deadline_missed: bool,
}

impl DrsBudgetSample {
    /// Builds a sample from raw nanoseconds and deadline status.
    pub const fn new(work_ns: u64, deadline_missed: bool) -> Self {
        Self {
            work_ns,
            deadline_missed,
        }
    }

    /// Builds a sample directly from [`crate::check_deadline`] output.
    pub const fn from_deadline(work_ns: u64, status: DeadlineStatus) -> Self {
        Self {
            work_ns,
            deadline_missed: matches!(status, DeadlineStatus::Late { .. }),
        }
    }
}

/// Classification of one completed Auto-DRS observation window.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WindowClassification {
    /// Frame time or missed deadlines exceeded the high watermark.
    Overloaded,
    /// Zero missed deadlines and p95 usage stayed below the low watermark.
    UnderBudget,
    /// Between watermarks (hysteresis deadband).
    Neutral,
}

impl WindowClassification {
    /// Stable lowercase identifier.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Overloaded => "overloaded",
            Self::UnderBudget => "under_budget",
            Self::Neutral => "neutral",
        }
    }
}

/// Scale transition applied after evaluating one window.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DrsAction {
    /// Keep current render scale.
    Hold,
    /// Lower render scale by `step_down_mille`.
    DecreaseScale,
    /// Raise render scale by `step_up_mille`.
    IncreaseScale,
}

impl DrsAction {
    /// Stable lowercase identifier.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Hold => "hold",
            Self::DecreaseScale => "decrease_scale",
            Self::IncreaseScale => "increase_scale",
        }
    }
}

/// Deterministic cause for an [`AutoDrsEvent`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DrsReason {
    Cooldown,
    Paused,
    OverloadEvidence,
    HeadroomEvidence,
    NeutralBand,
    OverloadResponse,
    HeadroomRecovery,
    MinimumBound,
    MaximumBound,
}

impl DrsReason {
    /// Stable lowercase identifier.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Cooldown => "cooldown",
            Self::Paused => "paused",
            Self::OverloadEvidence => "overload_evidence",
            Self::HeadroomEvidence => "headroom_evidence",
            Self::NeutralBand => "neutral_band",
            Self::OverloadResponse => "overload_response",
            Self::HeadroomRecovery => "headroom_recovery",
            Self::MinimumBound => "minimum_bound",
            Self::MaximumBound => "maximum_bound",
        }
    }
}

/// Complete, immediately consumable decision record emitted at each window end.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AutoDrsEvent {
    pub window_index: u64,
    pub frames_in_window: usize,
    pub late_frames: u32,
    pub p95_usage_ppm: u64,
    pub classification: WindowClassification,
    pub action: DrsAction,
    pub reason: DrsReason,
    pub scale_before: RenderScaleMille,
    pub scale_after: RenderScaleMille,
    pub sampling: SamplingRecommendation,
    pub cooldown_before: u32,
    pub cooldown_after: u32,
    pub overload_streak_after: u32,
    pub headroom_streak_after: u32,
}

impl core::fmt::Display for AutoDrsEvent {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(
            formatter,
            "window={} frames={} late={} p95_usage_ppm={} class={} action={} reason={} scale_before_mille={} scale_after_mille={} filter={} sharpness_mille={} cooldown_before={} cooldown_after={} overload_streak={} headroom_streak={}",
            self.window_index,
            self.frames_in_window,
            self.late_frames,
            self.p95_usage_ppm,
            self.classification.as_str(),
            self.action.as_str(),
            self.reason.as_str(),
            self.scale_before.get(),
            self.scale_after.get(),
            self.sampling.filter.as_str(),
            self.sampling.sharpness_mille,
            self.cooldown_before,
            self.cooldown_after,
            self.overload_streak_after,
            self.headroom_streak_after,
        )
    }
}

/// Bounded session summary for [`AutoDrsController`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AutoDrsReport {
    pub initial_scale: RenderScaleMille,
    pub final_scale: RenderScaleMille,
    pub min_observed_scale: RenderScaleMille,
    pub max_observed_scale: RenderScaleMille,
    pub windows_evaluated: u64,
    pub overloaded_windows: u64,
    pub under_budget_windows: u64,
    pub neutral_windows: u64,
    pub downscales: u64,
    pub upscales: u64,
    pub cooldown_windows_remaining: u32,
    pub last_p95_usage_ppm: Option<u64>,
    pub last_event: Option<AutoDrsEvent>,
}

/// Configuration or manual-override rejection from Auto-DRS.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AutoDrsError {
    ScaleOutOfRange,
    ZeroFrameBudget,
    InvalidWindowFrames,
    InvertedScaleBounds,
    InitialScaleOutOfBounds,
    ZeroScaleStep,
    InvertedWatermarks,
    ZeroStreakRequirement,
}

impl core::fmt::Display for AutoDrsError {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let message = match self {
            Self::ScaleOutOfRange => "render scale must stay within [500, 1500] per-mille",
            Self::ZeroFrameBudget => "frame budget must be nonzero",
            Self::InvalidWindowFrames => "DRS window frames must be within [4, 120]",
            Self::InvertedScaleBounds => "minimum render scale cannot exceed maximum",
            Self::InitialScaleOutOfBounds => "initial render scale is outside [min, max]",
            Self::ZeroScaleStep => "scale step must be nonzero",
            Self::InvertedWatermarks => "low watermark must be strictly below high watermark",
            Self::ZeroStreakRequirement => "hysteresis streak requirements must be nonzero",
        };
        formatter.write_str(message)
    }
}

impl std::error::Error for AutoDrsError {}

/// Deterministic, zero-allocation windowed Auto-DRS controller.
#[derive(Clone, Debug)]
pub struct AutoDrsController {
    config: AutoDrsConfig,
    window_usage_ppm: [u64; MAX_DRS_WINDOW_FRAMES],
    window_len: usize,
    window_late_frames: u32,
    overload_streak: u32,
    headroom_streak: u32,
    paused: bool,
    report: AutoDrsReport,
}

impl AutoDrsController {
    /// Creates a validated controller starting at `config.initial_scale`.
    pub fn new(config: AutoDrsConfig) -> Result<Self, AutoDrsError> {
        let config = config.validate()?;
        Ok(Self {
            config,
            window_usage_ppm: [0; MAX_DRS_WINDOW_FRAMES],
            window_len: 0,
            window_late_frames: 0,
            overload_streak: 0,
            headroom_streak: 0,
            paused: false,
            report: AutoDrsReport {
                initial_scale: config.initial_scale,
                final_scale: config.initial_scale,
                min_observed_scale: config.initial_scale,
                max_observed_scale: config.initial_scale,
                windows_evaluated: 0,
                overloaded_windows: 0,
                under_budget_windows: 0,
                neutral_windows: 0,
                downscales: 0,
                upscales: 0,
                cooldown_windows_remaining: 0,
                last_p95_usage_ppm: None,
                last_event: None,
            },
        })
    }

    /// Validated controller configuration.
    pub const fn config(&self) -> AutoDrsConfig {
        self.config
    }

    /// Currently active render scale.
    pub const fn current_scale(&self) -> RenderScaleMille {
        self.report.final_scale
    }

    /// Sampling & sharpening recommendation matching [`Self::current_scale`].
    pub const fn sampling_recommendation(&self) -> SamplingRecommendation {
        SamplingRecommendation::from_scale(self.report.final_scale)
    }

    /// Whether automatic transitions are paused (manual slider mode).
    pub const fn is_paused(&self) -> bool {
        self.paused
    }

    /// Bounded diagnostic report.
    pub const fn report(&self) -> AutoDrsReport {
        self.report
    }

    /// Pauses or resumes automatic scaling without discarding the active scale.
    pub fn set_paused(&mut self, paused: bool) {
        self.paused = paused;
        if paused {
            self.overload_streak = 0;
            self.headroom_streak = 0;
        }
    }

    /// Applies an explicit scale (e.g., from a user slider) within configured bounds.
    pub fn set_manual_scale(&mut self, scale: RenderScaleMille) -> Result<(), AutoDrsError> {
        if scale < self.config.min_scale || scale > self.config.max_scale {
            return Err(AutoDrsError::ScaleOutOfRange);
        }
        self.report.final_scale = scale;
        if scale < self.report.min_observed_scale {
            self.report.min_observed_scale = scale;
        }
        if scale > self.report.max_observed_scale {
            self.report.max_observed_scale = scale;
        }
        self.overload_streak = 0;
        self.headroom_streak = 0;
        self.report.cooldown_windows_remaining = self.config.cooldown_windows;
        Ok(())
    }

    /// Discards an incomplete observation window and resets streak evidence
    /// when a loading/pause stall interrupts continuous frame timing.
    pub fn discard_current_window(&mut self) {
        self.window_len = 0;
        self.window_late_frames = 0;
        self.overload_streak = 0;
        self.headroom_streak = 0;
    }

    /// Resets window accumulators, streaks, cooldown, and active scale for a fresh session.
    pub fn reset(&mut self) {
        self.window_len = 0;
        self.window_late_frames = 0;
        self.overload_streak = 0;
        self.headroom_streak = 0;
        self.paused = false;
        self.report = AutoDrsReport {
            initial_scale: self.config.initial_scale,
            final_scale: self.config.initial_scale,
            min_observed_scale: self.config.initial_scale,
            max_observed_scale: self.config.initial_scale,
            windows_evaluated: 0,
            overloaded_windows: 0,
            under_budget_windows: 0,
            neutral_windows: 0,
            downscales: 0,
            upscales: 0,
            cooldown_windows_remaining: 0,
            last_p95_usage_ppm: None,
            last_event: None,
        };
    }

    /// Feeds one frame sample; emits an [`AutoDrsEvent`] whenever a window completes.
    pub fn observe(&mut self, sample: DrsBudgetSample) -> Option<AutoDrsEvent> {
        let usage_ppm = u64::try_from(
            (u128::from(sample.work_ns) * 1_000_000) / u128::from(self.config.frame_budget_ns),
        )
        .unwrap_or(u64::MAX);

        self.window_usage_ppm[self.window_len] = usage_ppm;
        self.window_len += 1;
        if sample.deadline_missed {
            self.window_late_frames = self.window_late_frames.saturating_add(1);
        }

        if self.window_len < self.config.window_frames {
            return None;
        }

        let frames_in_window = self.window_len;
        let late_frames = self.window_late_frames;
        let p95_usage_ppm = compute_p95(&mut self.window_usage_ppm[..frames_in_window]);
        self.window_len = 0;
        self.window_late_frames = 0;

        Some(self.evaluate_window(frames_in_window, late_frames, p95_usage_ppm))
    }

    fn evaluate_window(
        &mut self,
        frames_in_window: usize,
        late_frames: u32,
        p95_usage_ppm: u64,
    ) -> AutoDrsEvent {
        self.report.windows_evaluated = self.report.windows_evaluated.saturating_add(1);
        self.report.last_p95_usage_ppm = Some(p95_usage_ppm);

        let classification = if late_frames >= self.config.overload_late_frames
            || p95_usage_ppm >= self.config.high_watermark_ppm
        {
            self.report.overloaded_windows = self.report.overloaded_windows.saturating_add(1);
            WindowClassification::Overloaded
        } else if late_frames == 0 && p95_usage_ppm <= self.config.low_watermark_ppm {
            self.report.under_budget_windows = self.report.under_budget_windows.saturating_add(1);
            WindowClassification::UnderBudget
        } else {
            self.report.neutral_windows = self.report.neutral_windows.saturating_add(1);
            WindowClassification::Neutral
        };

        let scale_before = self.report.final_scale;
        let cooldown_before = self.report.cooldown_windows_remaining;

        let (action, reason) = if self.paused {
            self.overload_streak = 0;
            self.headroom_streak = 0;
            (DrsAction::Hold, DrsReason::Paused)
        } else if cooldown_before != 0 {
            self.report.cooldown_windows_remaining -= 1;
            self.overload_streak = 0;
            self.headroom_streak = 0;
            (DrsAction::Hold, DrsReason::Cooldown)
        } else {
            match classification {
                WindowClassification::Overloaded => {
                    self.overload_streak = self.overload_streak.saturating_add(1);
                    self.headroom_streak = 0;
                    if self.overload_streak >= self.config.overload_windows_required {
                        if self.decrease_scale() {
                            (DrsAction::DecreaseScale, DrsReason::OverloadResponse)
                        } else {
                            (DrsAction::Hold, DrsReason::MinimumBound)
                        }
                    } else {
                        (DrsAction::Hold, DrsReason::OverloadEvidence)
                    }
                }
                WindowClassification::UnderBudget => {
                    self.headroom_streak = self.headroom_streak.saturating_add(1);
                    self.overload_streak = 0;
                    if self.headroom_streak >= self.config.headroom_windows_required {
                        if self.increase_scale() {
                            (DrsAction::IncreaseScale, DrsReason::HeadroomRecovery)
                        } else {
                            (DrsAction::Hold, DrsReason::MaximumBound)
                        }
                    } else {
                        (DrsAction::Hold, DrsReason::HeadroomEvidence)
                    }
                }
                WindowClassification::Neutral => {
                    self.overload_streak = 0;
                    self.headroom_streak = 0;
                    (DrsAction::Hold, DrsReason::NeutralBand)
                }
            }
        };

        let scale_after = self.report.final_scale;
        let event = AutoDrsEvent {
            window_index: self.report.windows_evaluated,
            frames_in_window,
            late_frames,
            p95_usage_ppm,
            classification,
            action,
            reason,
            scale_before,
            scale_after,
            sampling: SamplingRecommendation::from_scale(scale_after),
            cooldown_before,
            cooldown_after: self.report.cooldown_windows_remaining,
            overload_streak_after: self.overload_streak,
            headroom_streak_after: self.headroom_streak,
        };
        self.report.last_event = Some(event);
        event
    }

    fn decrease_scale(&mut self) -> bool {
        let current = self.report.final_scale.get();
        let min = self.config.min_scale.get();
        let next = current.saturating_sub(self.config.step_down_mille).max(min);
        if next == current {
            return false;
        }
        self.report.final_scale = RenderScaleMille(next);
        if self.report.final_scale < self.report.min_observed_scale {
            self.report.min_observed_scale = self.report.final_scale;
        }
        self.report.downscales = self.report.downscales.saturating_add(1);
        self.overload_streak = 0;
        self.headroom_streak = 0;
        self.report.cooldown_windows_remaining = self.config.cooldown_windows;
        true
    }

    fn increase_scale(&mut self) -> bool {
        let current = self.report.final_scale.get();
        let max = self.config.max_scale.get();
        let next = current.saturating_add(self.config.step_up_mille).min(max);
        if next == current {
            return false;
        }
        self.report.final_scale = RenderScaleMille(next);
        if self.report.final_scale > self.report.max_observed_scale {
            self.report.max_observed_scale = self.report.final_scale;
        }
        self.report.upscales = self.report.upscales.saturating_add(1);
        self.overload_streak = 0;
        self.headroom_streak = 0;
        self.report.cooldown_windows_remaining = self.config.cooldown_windows;
        true
    }
}

fn compute_p95(slice: &mut [u64]) -> u64 {
    slice.sort_unstable();
    let index = (slice.len() - 1).saturating_mul(95) / 100;
    slice[index]
}

#[cfg(test)]
mod tests {
    use snail_core::{ClockDomain, DurationNs, TimestampNs};

    use super::*;

    fn push_window(ctrl: &mut AutoDrsController, work_ns: u64, late: bool) -> AutoDrsEvent {
        let n = ctrl.config().window_frames;
        let mut last = None;
        for _ in 0..n {
            last = ctrl.observe(DrsBudgetSample::new(work_ns, late));
        }
        last.expect("completed window emits event")
    }

    #[test]
    fn config_rejects_invalid_bounds_and_watermarks() {
        assert_eq!(
            AutoDrsConfig::for_refresh_rate_millihz(0),
            Err(AutoDrsError::ZeroFrameBudget)
        );
        let mut bad = AutoDrsConfig::for_refresh_rate_millihz(90_000).unwrap();
        bad.low_watermark_ppm = bad.high_watermark_ppm;
        assert_eq!(bad.validate(), Err(AutoDrsError::InvertedWatermarks));

        let mut bad_window = AutoDrsConfig::for_refresh_rate_millihz(90_000).unwrap();
        bad_window.window_frames = 3;
        assert_eq!(
            bad_window.validate(),
            Err(AutoDrsError::InvalidWindowFrames)
        );
    }

    #[test]
    fn two_overloaded_windows_reduce_scale_and_recommend_cas() {
        let cfg = AutoDrsConfig::for_refresh_rate_millihz(90_000).unwrap();
        let mut ctrl = AutoDrsController::new(cfg).unwrap();

        let first = push_window(&mut ctrl, 10_200_000, false);
        assert_eq!(first.classification, WindowClassification::Overloaded);
        assert_eq!(first.action, DrsAction::Hold);
        assert_eq!(first.reason, DrsReason::OverloadEvidence);
        assert_eq!(ctrl.current_scale().get(), 1_000);

        let second = push_window(&mut ctrl, 10_200_000, false);
        assert_eq!(second.action, DrsAction::DecreaseScale);
        assert_eq!(second.reason, DrsReason::OverloadResponse);
        assert_eq!(second.scale_after.get(), 850);
        assert_eq!(second.cooldown_after, 3);
        assert_eq!(second.sampling.filter, SamplingFilter::BilinearCas);
        assert!(second.sampling.sharpness_mille > 0);
        assert!(second.sampling.mip_lod_bias_mille < 0);
    }

    #[test]
    fn cooldown_and_neutral_band_prevent_flicker() {
        let cfg = AutoDrsConfig::for_refresh_rate_millihz(90_000).unwrap();
        let mut ctrl = AutoDrsController::new(cfg).unwrap();

        push_window(&mut ctrl, 10_200_000, false);
        push_window(&mut ctrl, 10_200_000, false);
        assert_eq!(ctrl.current_scale().get(), 850);

        for _ in 0..3 {
            let ev = push_window(&mut ctrl, 10_500_000, true);
            assert_eq!(ev.action, DrsAction::Hold);
            assert_eq!(ev.reason, DrsReason::Cooldown);
        }
        assert_eq!(ctrl.current_scale().get(), 850);

        let ev_over = push_window(&mut ctrl, 10_200_000, false);
        assert_eq!(ev_over.overload_streak_after, 1);
        let ev_neutral = push_window(&mut ctrl, 8_500_000, false);
        assert_eq!(ev_neutral.classification, WindowClassification::Neutral);
        assert_eq!(ev_neutral.reason, DrsReason::NeutralBand);
        assert_eq!(ev_neutral.overload_streak_after, 0);
        assert_eq!(ctrl.current_scale().get(), 850);
    }

    #[test]
    fn four_under_budget_windows_recover_slowly_and_clamp_at_bounds() {
        let cfg = AutoDrsConfig::for_refresh_rate_millihz(90_000).unwrap();
        let mut ctrl = AutoDrsController::new(cfg).unwrap();

        push_window(&mut ctrl, 10_200_000, false);
        push_window(&mut ctrl, 10_200_000, false);
        assert_eq!(ctrl.current_scale().get(), 850);

        for _ in 0..3 {
            push_window(&mut ctrl, 5_000_000, false);
        }
        for _ in 0..3 {
            let ev = push_window(&mut ctrl, 5_000_000, false);
            assert_eq!(ev.reason, DrsReason::HeadroomEvidence);
        }
        let up = push_window(&mut ctrl, 5_000_000, false);
        assert_eq!(up.action, DrsAction::IncreaseScale);
        assert_eq!(up.reason, DrsReason::HeadroomRecovery);
        assert_eq!(up.scale_after.get(), 900);

        ctrl.set_manual_scale(RenderScaleMille::NATIVE).unwrap();
        for _ in 0..3 {
            push_window(&mut ctrl, 4_000_000, false);
        }
        for _ in 0..4 {
            let ev = push_window(&mut ctrl, 4_000_000, false);
            if ev.headroom_streak_after == 0 && ev.cooldown_before == 0 {
                assert_eq!(ev.reason, DrsReason::MaximumBound);
            }
        }
        assert_eq!(ctrl.current_scale(), RenderScaleMille::NATIVE);
    }

    #[test]
    fn deadline_status_missed_triggers_overload_and_manual_pause_holds() {
        let cfg = AutoDrsConfig::for_refresh_rate_millihz(72_000).unwrap();
        let mut ctrl = AutoDrsController::new(cfg).unwrap();
        let late = DeadlineStatus::Late {
            projected_completion: TimestampNs::new(ClockDomain::Pc, 20_000_000),
            lateness: DurationNs::new(1_000_000),
        };
        let n = ctrl.config().window_frames;
        for _ in 0..2 {
            for _ in 0..n {
                ctrl.observe(DrsBudgetSample::from_deadline(7_000_000, late));
            }
        }
        assert_eq!(ctrl.current_scale().get(), 850);

        ctrl.set_paused(true);
        let ev = push_window(&mut ctrl, 15_000_000, true);
        assert_eq!(ev.action, DrsAction::Hold);
        assert_eq!(ev.reason, DrsReason::Paused);
        assert_eq!(ctrl.current_scale().get(), 850);
    }

    #[test]
    fn dimension_snapping_and_event_formatting() {
        let scale = RenderScaleMille::from_percent(70).unwrap();
        assert_eq!(scale.apply_to_dimensions(1280, 720, 8), (896, 504));
        assert_eq!(scale.apply_to_dimensions(320, 180, 2), (224, 126));

        let rec = SamplingRecommendation::from_scale(scale);
        assert_eq!(rec.filter, SamplingFilter::Lanczos2Cas);
        assert_eq!(rec.sharpness_mille, 450);

        let cfg = AutoDrsConfig::for_refresh_rate_millihz(90_000).unwrap();
        let mut ctrl = AutoDrsController::new(cfg).unwrap();
        let ev = push_window(&mut ctrl, 10_200_000, false);
        let text = ev.to_string();
        assert!(text.contains("window=1"));
        assert!(text.contains("class=overloaded"));
        assert!(text.contains("reason=overload_evidence"));
    }

    #[test]
    fn discard_current_window_clears_partial_loading_spike() {
        let cfg = AutoDrsConfig::for_refresh_rate_millihz(72_000).unwrap();
        let mut ctrl = AutoDrsController::new(cfg).unwrap();
        let _ = push_window(&mut ctrl, 20_000_000, true);
        for _ in 0..10 {
            assert!(ctrl
                .observe(DrsBudgetSample::new(30_000_000, true))
                .is_none());
        }
        ctrl.discard_current_window();
        let ev = push_window(&mut ctrl, 20_000_000, true);
        assert_eq!(ev.action, DrsAction::Hold);
        assert_eq!(ev.reason, DrsReason::OverloadEvidence);
        assert_eq!(ev.overload_streak_after, 1);
        assert_eq!(ctrl.current_scale().get(), 1_000);
    }
}
