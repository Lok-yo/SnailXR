#![doc = include_str!("../README.md")]

use snail_core::{ClockDomain, TimestampNs};

/// Maximum recent observations retained for one latency distribution.
pub const MAX_LATENCY_SAMPLES: usize = 512;

/// Exact summary of a bounded recent latency window.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct LatencySummary {
    /// Observations seen over the complete session lifetime.
    pub total_observations: u64,
    /// Recent observations retained for percentile calculation.
    pub retained_observations: u16,
    /// Smallest retained value.
    pub minimum_ns: i64,
    /// Retained-window median.
    pub p50_ns: i64,
    /// Retained-window 95th percentile.
    pub p95_ns: i64,
    /// Largest retained value.
    pub maximum_ns: i64,
}

/// Fixed-capacity nanosecond sample window for percentile summaries.
///
/// Dropping oldest samples when full is intentional: realtime paths must never
/// allocate or block on telemetry.
#[derive(Clone, Debug)]
pub struct LatencyWindow {
    values: [i64; MAX_LATENCY_SAMPLES],
    next: usize,
    retained: usize,
    total: u64,
}

impl Default for LatencyWindow {
    fn default() -> Self {
        Self {
            values: [0; MAX_LATENCY_SAMPLES],
            next: 0,
            retained: 0,
            total: 0,
        }
    }
}

impl LatencyWindow {
    /// Records one non-negative duration sample in nanoseconds.
    ///
    /// Negative values are ignored so clock skew cannot poison percentiles.
    pub fn observe(&mut self, value_ns: i64) {
        if value_ns < 0 {
            return;
        }
        self.values[self.next] = value_ns;
        self.next = (self.next + 1) % MAX_LATENCY_SAMPLES;
        self.retained = (self.retained + 1).min(MAX_LATENCY_SAMPLES);
        self.total = self.total.saturating_add(1);
    }

    /// Returns a percentile summary when at least one sample was retained.
    pub fn summary(&self) -> Option<LatencySummary> {
        if self.retained == 0 {
            return None;
        }
        let mut sorted = [0_i64; MAX_LATENCY_SAMPLES];
        sorted[..self.retained].copy_from_slice(&self.values[..self.retained]);
        sorted[..self.retained].sort_unstable();
        let retained_observations =
            u16::try_from(self.retained).expect("fixed diagnostic capacity always fits in u16");
        Some(LatencySummary {
            total_observations: self.total,
            retained_observations,
            minimum_ns: sorted[0],
            p50_ns: percentile(&sorted[..self.retained], 50),
            p95_ns: percentile(&sorted[..self.retained], 95),
            maximum_ns: sorted[self.retained - 1],
        })
    }
}

fn percentile(sorted: &[i64], percentile: usize) -> i64 {
    let index = (sorted.len() - 1).saturating_mul(percentile) / 100;
    sorted[index]
}

/// Signed elapsed nanoseconds between two timestamps in the same clock domain.
pub fn same_domain_latency_ns(later: TimestampNs, earlier: TimestampNs) -> Option<i64> {
    if later.domain() != earlier.domain() {
        return None;
    }
    let later_ns = i64::try_from(later.as_nanos()).ok()?;
    let earlier_ns = i64::try_from(earlier.as_nanos()).ok()?;
    later_ns.checked_sub(earlier_ns)
}

/// M10 PCVR end-to-end latency hooks (bounded, non-blocking).
///
/// Clock domains stay strictly separated:
/// - PC render/IPC/GPU/encode/TX durations (`vrclient_render_work`, `ipc_queue_to_encode`,
///   `gpu_vk_compose`, `vaapi_encode`, `capture_encode`, `udp_tx_burst`)
/// - LAN source→receive (`lan_source_to_receive`)
/// - Headset timings (`quest_reassembly`, `quest_decode`, `quest_ahb_convert`,
///   `pose_age_at_present`, `source_mapped_to_present`)
#[derive(Clone, Debug, Default)]
pub struct E2eLatencyHooks {
    vrclient_render_work: LatencyWindow,
    ipc_queue_to_encode: LatencyWindow,
    gpu_vk_compose: LatencyWindow,
    vaapi_encode: LatencyWindow,
    capture_encode: LatencyWindow,
    udp_tx_burst: LatencyWindow,
    quest_reassembly: LatencyWindow,
    quest_decode: LatencyWindow,
    quest_ahb_convert: LatencyWindow,
    pose_age_at_present: LatencyWindow,
    source_mapped_to_present: LatencyWindow,
    lan_source_to_receive: LatencyWindow,
    remote_quest_reassembly: Option<LatencySummary>,
    remote_quest_decode: Option<LatencySummary>,
    remote_quest_ahb_convert: Option<LatencySummary>,
    remote_pose_age_at_present: Option<LatencySummary>,
    remote_source_mapped_to_present: Option<LatencySummary>,
    remote_lan_source_to_receive: Option<LatencySummary>,
    remote_rtt_ns: Option<u64>,
    remote_clock_uncertainty_ns: Option<u64>,
    remote_presentation_late_drops: Option<u64>,
}

/// Snapshot of all PCVR latency windows.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct E2eLatencySnapshot {
    pub vrclient_render_work: Option<LatencySummary>,
    pub ipc_queue_to_encode: Option<LatencySummary>,
    pub gpu_vk_compose: Option<LatencySummary>,
    pub vaapi_encode: Option<LatencySummary>,
    pub capture_encode: Option<LatencySummary>,
    pub udp_tx_burst: Option<LatencySummary>,
    pub quest_reassembly: Option<LatencySummary>,
    pub quest_decode: Option<LatencySummary>,
    pub quest_ahb_convert: Option<LatencySummary>,
    pub pose_age_at_present: Option<LatencySummary>,
    pub source_mapped_to_present: Option<LatencySummary>,
    pub lan_source_to_receive: Option<LatencySummary>,
    pub rtt_ns: Option<u64>,
    pub clock_uncertainty_ns: Option<u64>,
    pub presentation_late_drops: Option<u64>,
}

impl E2eLatencySnapshot {
    /// Formats one concise multi-stage `ms` breakdown (`p50/p95/max`) for operator logs.
    pub fn format_stage_summary(&self) -> String {
        fn fmt_opt(label: &str, s: Option<LatencySummary>) -> String {
            match s {
                Some(v) => format!(
                    "{label}={:.2}/{:.2}/{:.2}ms",
                    v.p50_ns as f64 / 1_000_000.0,
                    v.p95_ns as f64 / 1_000_000.0,
                    v.maximum_ns as f64 / 1_000_000.0,
                ),
                None => format!("{label}=None"),
            }
        }
        let rtt = self.rtt_ns.map_or_else(
            || "rtt=None".to_owned(),
            |ns| format!("rtt={:.2}ms", ns as f64 / 1_000_000.0),
        );
        [
            fmt_opt("game", self.vrclient_render_work),
            fmt_opt("ipc", self.ipc_queue_to_encode),
            fmt_opt("vk", self.gpu_vk_compose),
            fmt_opt("vaapi", self.vaapi_encode),
            fmt_opt("cap_enc", self.capture_encode),
            fmt_opt("udp_tx", self.udp_tx_burst),
            fmt_opt("lan", self.lan_source_to_receive),
            fmt_opt("reasm", self.quest_reassembly),
            fmt_opt("dec", self.quest_decode),
            fmt_opt("ahb", self.quest_ahb_convert),
            fmt_opt("pose_age", self.pose_age_at_present),
            fmt_opt("e2e", self.source_mapped_to_present),
            rtt,
        ]
        .join(" ")
    }
}

impl E2eLatencyHooks {
    /// Records OpenVR client render/submit duration (`WaitGetPoses` -> `Submit`) in nanoseconds.
    pub fn observe_vrclient_render_work(&mut self, duration_ns: i64) {
        self.vrclient_render_work.observe(duration_ns);
    }

    /// Records host IPC queue wait before GPU compose starts in nanoseconds.
    pub fn observe_ipc_queue_to_encode(&mut self, duration_ns: i64) {
        self.ipc_queue_to_encode.observe(duration_ns);
    }

    /// Records Vulkan `dynamic_sbs_nv12.comp` compose execution duration in nanoseconds.
    pub fn observe_gpu_vk_compose(&mut self, duration_ns: i64) {
        self.gpu_vk_compose.observe(duration_ns);
    }

    /// Records VA-API hardware encode + bitstream map duration in nanoseconds.
    pub fn observe_vaapi_encode(&mut self, duration_ns: i64) {
        self.vaapi_encode.observe(duration_ns);
    }

    /// Records PC capture/IPC→encode duration in nanoseconds.
    pub fn observe_capture_encode(&mut self, duration_ns: i64) {
        self.capture_encode.observe(duration_ns);
    }

    /// Records PC UDP fragment emission burst duration in nanoseconds.
    pub fn observe_udp_tx_burst(&mut self, duration_ns: i64) {
        self.udp_tx_burst.observe(duration_ns);
    }

    /// Records Quest packet reassembly duration (`first fragment` -> `complete frame`) in nanoseconds.
    pub fn observe_quest_reassembly(&mut self, duration_ns: i64) {
        self.quest_reassembly.observe(duration_ns);
    }

    /// Records Quest `MediaCodec` admission-to-output duration in nanoseconds.
    pub fn observe_quest_decode(&mut self, duration_ns: i64) {
        self.quest_decode.observe(duration_ns);
    }

    /// Records Quest Vulkan AHB-to-swapchain blit duration in nanoseconds.
    pub fn observe_quest_ahb_convert(&mut self, duration_ns: i64) {
        self.quest_ahb_convert.observe(duration_ns);
    }

    /// Records latest headset-reported quantile summaries and sync RTT on PC.
    #[allow(clippy::too_many_arguments)]
    pub fn update_remote_quest_telemetry(
        &mut self,
        reassembly: Option<LatencySummary>,
        decode: Option<LatencySummary>,
        ahb_convert: Option<LatencySummary>,
        pose_age_at_present: Option<LatencySummary>,
        source_mapped_to_present: Option<LatencySummary>,
        lan_source_to_receive: Option<LatencySummary>,
        rtt_ns: Option<u64>,
        clock_uncertainty_ns: Option<u64>,
        presentation_late_drops: Option<u64>,
    ) {
        self.remote_quest_reassembly = reassembly;
        self.remote_quest_decode = decode;
        self.remote_quest_ahb_convert = ahb_convert;
        self.remote_pose_age_at_present = pose_age_at_present;
        self.remote_source_mapped_to_present = source_mapped_to_present;
        self.remote_lan_source_to_receive = lan_source_to_receive;
        self.remote_rtt_ns = rtt_ns;
        self.remote_clock_uncertainty_ns = clock_uncertainty_ns;
        self.remote_presentation_late_drops = presentation_late_drops;
    }

    /// Records pose age at presentation (`present_now - render_pose_time`).
    ///
    /// Both timestamps must be in the headset domain.
    pub fn observe_pose_age_at_present(
        &mut self,
        present_now: TimestampNs,
        render_pose_time: TimestampNs,
    ) -> bool {
        if present_now.domain() != ClockDomain::Headset
            || render_pose_time.domain() != ClockDomain::Headset
        {
            return false;
        }
        let Some(latency_ns) = same_domain_latency_ns(present_now, render_pose_time) else {
            return false;
        };
        self.pose_age_at_present.observe(latency_ns);
        true
    }

    /// Records mapped PC source→present latency when clock mapping is available.
    ///
    /// `mapped_source_time` must already be converted into the headset domain.
    pub fn observe_source_mapped_to_present(
        &mut self,
        present_now: TimestampNs,
        mapped_source_time: TimestampNs,
    ) -> bool {
        if present_now.domain() != ClockDomain::Headset
            || mapped_source_time.domain() != ClockDomain::Headset
        {
            return false;
        }
        let Some(latency_ns) = same_domain_latency_ns(present_now, mapped_source_time) else {
            return false;
        };
        self.source_mapped_to_present.observe(latency_ns);
        true
    }

    /// Records host LAN `receive_time_pc - source_time_pc` (same PC clock).
    pub fn observe_lan_source_to_receive(
        &mut self,
        receive_time: TimestampNs,
        source_time: TimestampNs,
    ) -> bool {
        if receive_time.domain() != ClockDomain::Pc || source_time.domain() != ClockDomain::Pc {
            return false;
        }
        let Some(latency_ns) = same_domain_latency_ns(receive_time, source_time) else {
            return false;
        };
        self.lan_source_to_receive.observe(latency_ns);
        true
    }

    /// Records headset LAN `receive_time_hs - mapped_source_time_hs` (same Headset clock).
    pub fn observe_headset_lan_source_to_receive(
        &mut self,
        receive_time: TimestampNs,
        mapped_source_time: TimestampNs,
    ) -> bool {
        if receive_time.domain() != ClockDomain::Headset
            || mapped_source_time.domain() != ClockDomain::Headset
        {
            return false;
        }
        let Some(latency_ns) = same_domain_latency_ns(receive_time, mapped_source_time) else {
            return false;
        };
        self.lan_source_to_receive.observe(latency_ns);
        true
    }

    /// Bounded snapshot for session reports and device checklists.
    pub fn snapshot(&self) -> E2eLatencySnapshot {
        E2eLatencySnapshot {
            vrclient_render_work: self.vrclient_render_work.summary(),
            ipc_queue_to_encode: self.ipc_queue_to_encode.summary(),
            gpu_vk_compose: self.gpu_vk_compose.summary(),
            vaapi_encode: self.vaapi_encode.summary(),
            capture_encode: self.capture_encode.summary(),
            udp_tx_burst: self.udp_tx_burst.summary(),
            quest_reassembly: self
                .quest_reassembly
                .summary()
                .or(self.remote_quest_reassembly),
            quest_decode: self.quest_decode.summary().or(self.remote_quest_decode),
            quest_ahb_convert: self
                .quest_ahb_convert
                .summary()
                .or(self.remote_quest_ahb_convert),
            pose_age_at_present: self
                .pose_age_at_present
                .summary()
                .or(self.remote_pose_age_at_present),
            source_mapped_to_present: self
                .source_mapped_to_present
                .summary()
                .or(self.remote_source_mapped_to_present),
            lan_source_to_receive: self
                .lan_source_to_receive
                .summary()
                .or(self.remote_lan_source_to_receive),
            rtt_ns: self.remote_rtt_ns,
            clock_uncertainty_ns: self.remote_clock_uncertainty_ns,
            presentation_late_drops: self.remote_presentation_late_drops,
        }
    }
}

/// Bounded summary of Auto-DRS scaling & sharpening activity in one session.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct DrsTelemetrySnapshot {
    pub initial_scale_mille: u16,
    pub current_scale_mille: u16,
    pub min_scale_mille: u16,
    pub max_scale_mille: u16,
    pub current_sharpness_mille: u16,
    pub windows_evaluated: u64,
    pub overloaded_windows: u64,
    pub under_budget_windows: u64,
    pub downscales: u64,
    pub upscales: u64,
    pub last_p95_usage_ppm: Option<u64>,
}

/// Non-blocking Auto-DRS session telemetry tracker.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DrsTelemetry {
    snapshot: DrsTelemetrySnapshot,
}

impl DrsTelemetry {
    /// Initializes DRS telemetry from the starting render scale.
    pub const fn new(initial_scale_mille: u16) -> Self {
        Self {
            snapshot: DrsTelemetrySnapshot {
                initial_scale_mille,
                current_scale_mille: initial_scale_mille,
                min_scale_mille: initial_scale_mille,
                max_scale_mille: initial_scale_mille,
                current_sharpness_mille: 0,
                windows_evaluated: 0,
                overloaded_windows: 0,
                under_budget_windows: 0,
                downscales: 0,
                upscales: 0,
                last_p95_usage_ppm: None,
            },
        }
    }

    /// Records the result of one evaluated Auto-DRS window without allocations.
    #[allow(clippy::too_many_arguments)]
    pub fn record_window(
        &mut self,
        overloaded: bool,
        under_budget: bool,
        downscaled: bool,
        upscaled: bool,
        scale_mille: u16,
        sharpness_mille: u16,
        p95_usage_ppm: u64,
    ) {
        self.snapshot.windows_evaluated = self.snapshot.windows_evaluated.saturating_add(1);
        if overloaded {
            self.snapshot.overloaded_windows = self.snapshot.overloaded_windows.saturating_add(1);
        }
        if under_budget {
            self.snapshot.under_budget_windows =
                self.snapshot.under_budget_windows.saturating_add(1);
        }
        if downscaled {
            self.snapshot.downscales = self.snapshot.downscales.saturating_add(1);
        }
        if upscaled {
            self.snapshot.upscales = self.snapshot.upscales.saturating_add(1);
        }
        self.snapshot.current_scale_mille = scale_mille;
        self.snapshot.current_sharpness_mille = sharpness_mille;
        if scale_mille < self.snapshot.min_scale_mille {
            self.snapshot.min_scale_mille = scale_mille;
        }
        if scale_mille > self.snapshot.max_scale_mille {
            self.snapshot.max_scale_mille = scale_mille;
        }
        self.snapshot.last_p95_usage_ppm = Some(p95_usage_ppm);
    }

    /// Returns a bounded copy of the current Auto-DRS telemetry snapshot.
    pub const fn snapshot(&self) -> DrsTelemetrySnapshot {
        self.snapshot
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn latency_window_reports_p50_p95_and_lifetime_count() {
        let mut window = LatencyWindow::default();
        for value in 0..(MAX_LATENCY_SAMPLES + 9) {
            window.observe(i64::try_from(value).unwrap());
        }
        let summary = window.summary().expect("observations produce a summary");
        assert_eq!(
            summary.total_observations,
            u64::try_from(MAX_LATENCY_SAMPLES + 9).unwrap()
        );
        assert_eq!(
            summary.retained_observations,
            u16::try_from(MAX_LATENCY_SAMPLES).unwrap()
        );
        assert_eq!(summary.minimum_ns, 9);
        assert_eq!(summary.maximum_ns, 520);
        assert!(summary.p50_ns <= summary.p95_ns);
        assert!(summary.p95_ns <= summary.maximum_ns);
    }

    #[test]
    fn e2e_hooks_accept_same_domain_samples_only() {
        let mut hooks = E2eLatencyHooks::default();
        assert!(hooks.observe_pose_age_at_present(
            TimestampNs::new(ClockDomain::Headset, 30_000_000),
            TimestampNs::new(ClockDomain::Headset, 10_000_000),
        ));
        assert!(!hooks.observe_pose_age_at_present(
            TimestampNs::new(ClockDomain::Headset, 30_000_000),
            TimestampNs::new(ClockDomain::Pc, 10_000_000),
        ));
        assert!(hooks.observe_source_mapped_to_present(
            TimestampNs::new(ClockDomain::Headset, 40_000_000),
            TimestampNs::new(ClockDomain::Headset, 12_000_000),
        ));
        assert!(hooks.observe_lan_source_to_receive(
            TimestampNs::new(ClockDomain::Pc, 50_000_000),
            TimestampNs::new(ClockDomain::Pc, 45_000_000),
        ));
        hooks.observe_capture_encode(8_000_000);
        let snap = hooks.snapshot();
        let pose = snap.pose_age_at_present.expect("pose age");
        assert_eq!(pose.p50_ns, 20_000_000);
        let mapped = snap.source_mapped_to_present.expect("mapped e2e");
        assert_eq!(mapped.p50_ns, 28_000_000);
        let lan = snap.lan_source_to_receive.expect("lan");
        assert_eq!(lan.p50_ns, 5_000_000);
        let encode = snap.capture_encode.expect("encode");
        assert_eq!(encode.p50_ns, 8_000_000);
    }

    #[test]
    fn percentile_ordering_on_known_samples() {
        let mut window = LatencyWindow::default();
        for value in [10_i64, 20, 30, 40, 50, 60, 70, 80, 90, 100] {
            window.observe(value);
        }
        let summary = window.summary().expect("summary");
        // Same index rule as snail-server diagnostics: (n-1)*p/100.
        assert_eq!(summary.p50_ns, 50);
        assert_eq!(summary.p95_ns, 90);
    }

    #[test]
    fn drs_telemetry_tracks_bounds_and_transitions() {
        let mut drs = DrsTelemetry::new(1_000);
        drs.record_window(true, false, true, false, 850, 225, 910_000);
        drs.record_window(false, true, false, true, 900, 150, 610_000);
        let snap = drs.snapshot();
        assert_eq!(snap.initial_scale_mille, 1_000);
        assert_eq!(snap.current_scale_mille, 900);
        assert_eq!(snap.min_scale_mille, 850);
        assert_eq!(snap.max_scale_mille, 1_000);
        assert_eq!(snap.current_sharpness_mille, 150);
        assert_eq!(snap.downscales, 1);
        assert_eq!(snap.upscales, 1);
        assert_eq!(snap.last_p95_usage_ppm, Some(610_000));
    }

    #[test]
    fn stage_windows_and_remote_quest_fallback_populate_snapshot() {
        let mut hooks = E2eLatencyHooks::default();
        hooks.observe_vrclient_render_work(4_000_000);
        hooks.observe_ipc_queue_to_encode(200_000);
        hooks.observe_gpu_vk_compose(1_200_000);
        hooks.observe_vaapi_encode(3_100_000);
        hooks.observe_capture_encode(4_300_000);
        hooks.observe_udp_tx_burst(600_000);

        let remote_dec = LatencySummary {
            total_observations: 10,
            retained_observations: 10,
            minimum_ns: 2_000_000,
            p50_ns: 2_500_000,
            p95_ns: 3_200_000,
            maximum_ns: 3_500_000,
        };
        hooks.update_remote_quest_telemetry(
            None,
            Some(remote_dec),
            None,
            None,
            None,
            None,
            Some(3_000_000),
            Some(500_000),
            Some(2),
        );
        let snap = hooks.snapshot();
        assert_eq!(snap.vrclient_render_work.expect("game").p50_ns, 4_000_000);
        assert_eq!(snap.gpu_vk_compose.expect("vk").p50_ns, 1_200_000);
        assert_eq!(snap.vaapi_encode.expect("vaapi").p50_ns, 3_100_000);
        assert_eq!(snap.quest_decode, Some(remote_dec));
        assert_eq!(snap.rtt_ns, Some(3_000_000));
        assert_eq!(snap.presentation_late_drops, Some(2));
        let formatted = snap.format_stage_summary();
        assert!(formatted.contains("vk=1.20/1.20/1.20ms"));
        assert!(formatted.contains("dec=2.50/3.20/3.50ms"));
        assert!(formatted.contains("rtt=3.00ms"));
    }
}
