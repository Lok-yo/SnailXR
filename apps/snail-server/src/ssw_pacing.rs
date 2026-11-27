//! SSW game pacing on the PC (plan PR-9, RFC-0007 §4–5): whether
//! `snail-vrclient` runs `WaitGetPoses` at the full display rate or at half
//! (`locked_half`), sent to it as `ServerFrameFeedbackMsg::pace_divisor`.
//!
//! - `off`, `auto`: always full rate.
//! - `locked-half`: always half rate.
//! - `adaptive`: the `snail_ssw::PacingController` ladder, fed with its own
//!   load windows of game render work so it also works with Auto-DRS paused
//!   (the default). With Auto-DRS running, the ladder sees the DRS scale and
//!   only locks once DRS is at the 800 ‰ floor (decision S2).
//!
//! Nothing paces unless the headset can synthesize (`SSW_V1` negotiated):
//! halving the rate without synthesis would only judder.
//!
//! Deviation from RFC-0007 §5 for now: the ladder does not narrow the DRS
//! range itself (`PacingTarget::drs_floor_mille` is not applied); Auto-DRS
//! keeps the user's range and, while locked, measures work against the
//! doubled budget ([`SswPacing::drs_work_ns`]).

use snail_ssw::{LadderConfig, PacingController, SswMode, WindowLoad};

/// Load window length in display refreshes (about a third of a second at 90 Hz).
pub const LOAD_WINDOW_FRAMES: usize = 30;

/// Pacing state of one frame host.
#[derive(Debug)]
pub struct SswPacing {
    controller: PacingController,
    refresh_millihz: u32,
    window: Vec<u64>,
    window_loading: bool,
    divisor: u8,
}

/// What changed after a frame.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PacingChange {
    /// New divisor (1 or 2).
    pub divisor: u8,
}

impl SswPacing {
    pub fn new(refresh_millihz: u32) -> Self {
        Self {
            controller: PacingController::new(SswMode::Off, ladder(refresh_millihz, None)),
            refresh_millihz,
            window: Vec::with_capacity(LOAD_WINDOW_FRAMES),
            window_loading: false,
            divisor: 1,
        }
    }

    /// Divisor to send to `snail-vrclient` (1 = full rate, 2 = half).
    #[cfg(test)]
    pub const fn divisor(&self) -> u8 {
        self.divisor
    }

    /// Active SSW mode as the ladder sees it.
    #[cfg(test)]
    pub const fn mode(&self) -> SswMode {
        self.controller.mode()
    }

    /// New display rate: the ladder restarts. Returns any divisor change.
    pub fn set_refresh(&mut self, refresh_millihz: u32) -> Option<PacingChange> {
        if refresh_millihz != self.refresh_millihz && refresh_millihz > 0 {
            self.refresh_millihz = refresh_millihz;
            let mode = self.controller.mode();
            self.controller = PacingController::new(mode, ladder(refresh_millihz, None));
            self.window.clear();
            self.window_loading = false;
            return self.update_divisor();
        }
        None
    }

    /// A new game process connected: restart adaptive windows while keeping
    /// the configured mode (`locked-half` stays at 2, `adaptive` starts at 1).
    pub fn on_client_connected(&mut self) -> Option<PacingChange> {
        let mode = self.controller.mode();
        self.controller = PacingController::new(mode, ladder(self.refresh_millihz, None));
        self.window.clear();
        self.window_loading = false;
        self.update_divisor()
    }

    /// Mode from setting 15 (by wire index) and whether the headset can
    /// synthesize. Returns the change, if any.
    pub fn set_mode(&mut self, mode_index: u8, headset_synthesizes: bool) -> Option<PacingChange> {
        let mode = if headset_synthesizes {
            SswMode::from_setting(mode_index).unwrap_or(SswMode::Off)
        } else {
            SswMode::Off
        };
        if mode != self.controller.mode() {
            self.controller.set_mode(mode);
            self.window.clear();
            self.window_loading = false;
        }
        self.update_divisor()
    }

    /// Game render work as Auto-DRS should judge it: per display refresh,
    /// so a frame that fits two refreshes in `locked_half` is on budget.
    pub fn drs_work_ns(&self, work_ns: u64) -> u64 {
        work_ns / u64::from(self.divisor)
    }

    /// One game frame's render work. `drs_scale_mille` is the Auto-DRS
    /// scale, or `None` while Auto-DRS is paused (DRS cannot help, so the
    /// ladder treats it as already at its floor and maximum).
    pub fn observe_frame(
        &mut self,
        work_ns: u64,
        inter_frame_gap_ns: Option<u64>,
        drs_scale_mille: Option<u16>,
        drs_range_mille: (u16, u16),
    ) -> Option<PacingChange> {
        if self.controller.mode() != SswMode::Adaptive {
            return None;
        }
        let budget = full_rate_budget_ns(self.refresh_millihz);
        // World loads: gaps well beyond the paced frame time do not count.
        if inter_frame_gap_ns.is_some_and(|gap| gap > budget * 3 * u64::from(self.divisor)) {
            self.window_loading = true;
        }
        self.window.push(work_ns);
        // The ladder counts time in windows of `LOAD_WINDOW_FRAMES` display
        // refreshes; at half rate that is half as many game frames.
        if self.window.len() < LOAD_WINDOW_FRAMES / usize::from(self.divisor) {
            return None;
        }
        let mut sorted = std::mem::take(&mut self.window);
        sorted.sort_unstable();
        let p95 = sorted[(sorted.len() * 95).div_ceil(100) - 1];
        sorted.clear();
        self.window = sorted;
        let paced_budget = budget * u64::from(self.divisor);
        let (scale, (min, max)) = match drs_scale_mille {
            Some(scale) => (scale, drs_range_mille),
            None => (800, (800, 800)),
        };
        self.controller.set_drs_range(min, max);
        self.controller.on_window(WindowLoad {
            overloaded: p95 > paced_budget,
            under_budget: p95 * 10 < paced_budget * 7,
            p95_work_ns: p95,
            drs_scale_mille: scale,
            loading: std::mem::take(&mut self.window_loading),
        });
        self.update_divisor()
    }

    fn update_divisor(&mut self) -> Option<PacingChange> {
        let divisor = if self.controller.target().locked_half {
            2
        } else {
            1
        };
        (divisor != self.divisor).then(|| {
            self.divisor = divisor;
            PacingChange { divisor }
        })
    }
}

fn full_rate_budget_ns(refresh_millihz: u32) -> u64 {
    1_000_000_000_000 / u64::from(refresh_millihz.max(1))
}

fn ladder(refresh_millihz: u32, drs: Option<(u16, u16)>) -> LadderConfig {
    let (min, max) = drs.unwrap_or((800, 800));
    let mut config =
        LadderConfig::for_refresh(refresh_millihz.max(1), LOAD_WINDOW_FRAMES as u32, min, max);
    // Our windows are ~0.33 s: ask for ~1 s of overload before locking.
    config.enter_windows = 3;
    config
}

#[cfg(test)]
mod tests {
    use super::*;

    const HZ90: u32 = 90_000;
    const BUDGET: u64 = 11_111_111;

    fn run(pacing: &mut SswPacing, work_ns: u64, frames: usize) -> Vec<PacingChange> {
        (0..frames)
            .filter_map(|_| pacing.observe_frame(work_ns, Some(BUDGET), None, (700, 1000)))
            .collect()
    }

    #[test]
    fn locked_half_pacing_needs_a_headset_that_synthesizes() {
        let mut pacing = SswPacing::new(HZ90);
        assert_eq!(pacing.divisor(), 1);
        assert_eq!(pacing.set_mode(2, false), None);
        assert_eq!(pacing.divisor(), 1);
        assert_eq!(pacing.set_mode(2, true), Some(PacingChange { divisor: 2 }));
        assert_eq!(pacing.drs_work_ns(16_000_000), 8_000_000);
        assert_eq!(pacing.set_mode(1, true), Some(PacingChange { divisor: 1 }));
        assert_eq!(pacing.set_mode(1, true), None);
    }

    #[test]
    fn auto_and_off_never_halve_even_when_overloaded() {
        for mode in [0, 1] {
            let mut pacing = SswPacing::new(HZ90);
            pacing.set_mode(mode, true);
            assert!(run(&mut pacing, 20_000_000, 600).is_empty());
            assert_eq!(pacing.divisor(), 1);
        }
    }

    #[test]
    fn adaptive_locks_under_sustained_overload_and_releases_when_light() {
        let mut pacing = SswPacing::new(HZ90);
        pacing.set_mode(3, true);
        // 14 ms per frame does not fit 11.1 ms: after ~1 s it locks.
        let changes = run(&mut pacing, 14_000_000, LOAD_WINDOW_FRAMES * 3);
        assert_eq!(changes, [PacingChange { divisor: 2 }]);
        // 14 ms fits the 22.2 ms of half rate: it stays locked.
        assert!(run(&mut pacing, 14_000_000, LOAD_WINDOW_FRAMES * 30).is_empty());
        // Light (< 70 % of the full-rate budget) for 5 s releases it.
        let changes = run(&mut pacing, 6_000_000, 45 * 6);
        assert_eq!(changes, [PacingChange { divisor: 1 }]);
    }

    #[test]
    fn short_spikes_and_loading_windows_do_not_lock() {
        let mut pacing = SswPacing::new(HZ90);
        pacing.set_mode(3, true);
        // One overloaded window between light ones.
        assert!(run(&mut pacing, 6_000_000, LOAD_WINDOW_FRAMES).is_empty());
        assert!(run(&mut pacing, 20_000_000, LOAD_WINDOW_FRAMES).is_empty());
        assert!(run(&mut pacing, 6_000_000, LOAD_WINDOW_FRAMES).is_empty());
        // A world load: long gaps, the windows are ignored.
        for _ in 0..LOAD_WINDOW_FRAMES * 6 {
            assert_eq!(
                pacing.observe_frame(30_000_000, Some(200_000_000), None, (700, 1000)),
                None
            );
        }
        assert_eq!(pacing.divisor(), 1);
    }

    #[test]
    fn with_auto_drs_running_it_locks_only_at_the_drs_floor() {
        let mut pacing = SswPacing::new(HZ90);
        pacing.set_mode(3, true);
        for _ in 0..LOAD_WINDOW_FRAMES * 6 {
            let change = pacing.observe_frame(14_000_000, Some(BUDGET), Some(900), (700, 1000));
            assert_eq!(change, None, "DRS at 900 ‰ can still lower the load");
        }
        let changes: Vec<_> = (0..LOAD_WINDOW_FRAMES * 3)
            .filter_map(|_| pacing.observe_frame(14_000_000, Some(BUDGET), Some(800), (700, 1000)))
            .collect();
        assert_eq!(changes, [PacingChange { divisor: 2 }]);
    }

    #[test]
    fn a_new_refresh_rate_restarts_the_ladder() {
        let mut pacing = SswPacing::new(HZ90);
        pacing.set_mode(3, true);
        run(&mut pacing, 14_000_000, LOAD_WINDOW_FRAMES * 3);
        assert_eq!(pacing.divisor(), 2);
        assert_eq!(
            pacing.set_refresh(72_000),
            Some(PacingChange { divisor: 1 })
        );
        assert_eq!(pacing.divisor(), 1);
        assert_eq!(pacing.mode(), SswMode::Adaptive);
    }

    #[test]
    fn client_connect_resets_adaptive_and_mode_change_clears_loading() {
        let mut pacing = SswPacing::new(HZ90);
        pacing.set_mode(3, true);
        // Poison loading on a partial window, then reset via set_mode.
        assert_eq!(
            pacing.observe_frame(30_000_000, Some(200_000_000), None, (700, 1000)),
            None
        );
        pacing.set_mode(2, true);
        assert_eq!(pacing.on_client_connected(), None);
        assert_eq!(pacing.divisor(), 2);
        pacing.set_mode(3, true);
        assert_eq!(run(&mut pacing, 14_000_000, LOAD_WINDOW_FRAMES * 3), [PacingChange { divisor: 2 }]);
        assert_eq!(
            pacing.on_client_connected(),
            Some(PacingChange { divisor: 1 })
        );
        assert_eq!(pacing.divisor(), 1);
    }
}
