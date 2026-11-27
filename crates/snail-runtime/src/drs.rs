//! Portable Auto-DRS coupling contracts for external PCVR runtimes.
//!
//! Keeps OpenVR/SteamVR ABI symbols out of `snail-runtime` while defining the
//! exact feedback and target-geometry hooks used by `snail-server` and the
//! host's OpenVR `IVRSystem` / `IVRCompositor` adapter.

/// Frame render timing reported by a PC runtime or host encode pipeline.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct RenderTimingFeedback {
    /// GPU render work duration in nanoseconds when reported by the PC runtime.
    pub gpu_render_ns: Option<u64>,
    /// CPU frame submission duration in nanoseconds when available.
    pub cpu_submit_ns: Option<u64>,
    /// Host capture + encode duration in nanoseconds.
    pub encode_ns: u64,
    /// Whether the runtime or deadline check flagged a missed frame budget.
    pub deadline_missed: bool,
}

impl RenderTimingFeedback {
    /// Returns the primary work duration fed into Auto-DRS.
    ///
    /// Prefers GPU render time from the PC VR runtime (e.g., OpenVR
    /// `IVRCompositor` timings) when available, falling back to host
    /// capture+encode time on headless/pattern runs.
    pub const fn effective_work_ns(self) -> u64 {
        match self.gpu_render_ns {
            Some(gpu_ns) => gpu_ns,
            None => self.encode_ns,
        }
    }
}

/// Recommended render-target geometry and compensating sampling parameters.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RenderTargetGeometry {
    /// Unscaled 100% per-eye or stream base width in pixels.
    pub base_width: u32,
    /// Unscaled 100% per-eye or stream base height in pixels.
    pub base_height: u32,
    /// Recommended render width in pixels after Auto-DRS scaling.
    pub target_width: u32,
    /// Recommended render height in pixels after Auto-DRS scaling.
    pub target_height: u32,
    /// Active Auto-DRS scale in per-mille (`1_000` = 100%).
    pub scale_mille: u16,
    /// Recommended CAS sharpening strength in per-mille (`0..=800`).
    pub sharpness_mille: u16,
    /// Recommended texture mip LoD bias in milli-LoD (`-650..=0`).
    pub mip_lod_bias_mille: i16,
}

/// Boundary implemented by external PC runtimes (such as an OpenVR ABI bridge).
///
/// On an OpenVR host, [`Self::apply_recommended_render_size`] updates the value
/// returned by `IVRSystem::GetRecommendedRenderTargetSize` and emits
/// `VREvent_SteamVRSectionSettingChanged` while keeping the video stream canvas
/// fixed.
pub trait DynamicRenderTargetSink {
    /// Unscaled baseline render-target width and height in pixels.
    fn base_render_size(&self) -> (u32, u32);

    /// Applies an updated dynamic resolution and sampling hint.
    fn apply_recommended_render_size(&mut self, geometry: RenderTargetGeometry);

    /// Polls optional GPU/CPU render timing feedback from the external runtime.
    fn poll_render_timing(&mut self) -> Option<RenderTimingFeedback> {
        None
    }
}

/// Host/headless sink that records the latest applied geometry without OpenVR.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct NoopRenderTargetSink {
    base_width: u32,
    base_height: u32,
    last_applied: Option<RenderTargetGeometry>,
    updates_applied: u64,
}

impl NoopRenderTargetSink {
    /// Creates a sink anchored at the given baseline dimensions.
    pub const fn new(base_width: u32, base_height: u32) -> Self {
        Self {
            base_width,
            base_height,
            last_applied: None,
            updates_applied: 0,
        }
    }

    /// Most recent geometry published by Auto-DRS, if any.
    pub const fn last_applied(&self) -> Option<RenderTargetGeometry> {
        self.last_applied
    }

    /// Number of dynamic render-target updates received.
    pub const fn updates_applied(&self) -> u64 {
        self.updates_applied
    }
}

impl DynamicRenderTargetSink for NoopRenderTargetSink {
    fn base_render_size(&self) -> (u32, u32) {
        (self.base_width, self.base_height)
    }

    fn apply_recommended_render_size(&mut self, geometry: RenderTargetGeometry) {
        self.last_applied = Some(geometry);
        self.updates_applied = self.updates_applied.saturating_add(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn feedback_prefers_gpu_render_time_when_present() {
        let host_only = RenderTimingFeedback {
            gpu_render_ns: None,
            cpu_submit_ns: None,
            encode_ns: 3_500_000,
            deadline_missed: false,
        };
        assert_eq!(host_only.effective_work_ns(), 3_500_000);

        let openvr = RenderTimingFeedback {
            gpu_render_ns: Some(9_800_000),
            cpu_submit_ns: Some(1_100_000),
            encode_ns: 3_500_000,
            deadline_missed: true,
        };
        assert_eq!(openvr.effective_work_ns(), 9_800_000);
    }

    #[test]
    fn noop_sink_tracks_applied_geometry() {
        let mut sink = NoopRenderTargetSink::new(1_280, 720);
        assert_eq!(sink.base_render_size(), (1_280, 720));
        let geo = RenderTargetGeometry {
            base_width: 1_280,
            base_height: 720,
            target_width: 896,
            target_height: 504,
            scale_mille: 700,
            sharpness_mille: 450,
            mip_lod_bias_mille: -390,
        };
        sink.apply_recommended_render_size(geo);
        assert_eq!(sink.last_applied(), Some(geo));
        assert_eq!(sink.updates_applied(), 1);
    }
}
