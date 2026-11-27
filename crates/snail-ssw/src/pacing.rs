//! SSW modes (RFC-0007 §4) and the `adaptive` load ladder shared with
//! Auto-DRS (RFC-0007 §5, decision S2):
//!
//! 1. overload → DRS steps down to the ladder floor (800 ‰);
//! 2. still overloaded at that floor → `locked_half`;
//! 3. still overloaded in `locked_half` at that floor → DRS may go down to its
//!    configured minimum.
//!
//! The ladder never moves DRS itself: it only tells `snail-vrclient` whether
//! to lock the game at half rate and which floor the existing
//! `AutoDrsController` may use (`set_drs_bounds`).

/// Setting 15 (`SSW mode`).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SswMode {
    /// No synthesis.
    Off = 0,
    /// Synthesize only when a real frame is missing (default, decision S1).
    Auto = 1,
    /// Game paced at half the display rate, every other refresh synthesized.
    LockedHalf = 2,
    /// Switches between full rate and `locked_half` with the load ladder.
    Adaptive = 3,
}

impl SswMode {
    /// Default mode once SSW ships (decision S1).
    pub const DEFAULT: Self = Self::Auto;

    /// From the setting's enum index.
    pub const fn from_setting(value: u8) -> Option<Self> {
        match value {
            0 => Some(Self::Off),
            1 => Some(Self::Auto),
            2 => Some(Self::LockedHalf),
            3 => Some(Self::Adaptive),
            _ => None,
        }
    }

    /// Whether the PC computes and sends motion fields in this mode.
    pub const fn sends_fields(self) -> bool {
        !matches!(self, Self::Off)
    }
}

/// Ladder tunables.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct LadderConfig {
    /// Frame budget at the full display rate.
    pub full_rate_budget_ns: u64,
    /// Duration of one DRS evaluation window.
    pub window_ns: u64,
    /// DRS floor before `locked_half` engages (decision S2: 800 ‰).
    pub ladder_floor_mille: u16,
    /// The user's DRS minimum (setting 9).
    pub drs_min_mille: u16,
    /// The user's DRS maximum (setting 10).
    pub drs_max_mille: u16,
    /// Consecutive overloaded windows at the ladder floor to enter `locked_half`.
    pub enter_windows: u32,
    /// Consecutive overloaded windows in `locked_half` at the floor to release DRS further.
    pub deep_windows: u32,
    /// Consecutive under-budget windows at or above the floor to re-arm the floor.
    pub recover_windows: u32,
    /// Leave `locked_half` when p95 render work is below this share of the
    /// full-rate budget (ppm)…
    pub exit_usage_ppm: u32,
    /// …continuously for this long, with DRS at its maximum.
    pub exit_hold_ns: u64,
}

impl LadderConfig {
    /// Defaults for a display refresh rate in mHz and a DRS window of
    /// `window_frames` frames.
    pub fn for_refresh(
        refresh_millihz: u32,
        window_frames: u32,
        drs_min_mille: u16,
        drs_max_mille: u16,
    ) -> Self {
        let budget = 1_000_000_000_000u64 / u64::from(refresh_millihz.max(1));
        Self {
            full_rate_budget_ns: budget,
            window_ns: budget * u64::from(window_frames.max(1)),
            ladder_floor_mille: 800,
            drs_min_mille,
            drs_max_mille,
            enter_windows: 2,
            deep_windows: 2,
            recover_windows: 4,
            exit_usage_ppm: 700_000,
            exit_hold_ns: 5_000_000_000,
        }
    }

    /// Floor of steps 1–2, kept inside the user's DRS range.
    pub fn effective_ladder_floor(&self) -> u16 {
        self.ladder_floor_mille.clamp(
            self.drs_min_mille.min(self.drs_max_mille),
            self.drs_max_mille,
        )
    }
}

/// One DRS window as seen by the ladder.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct WindowLoad {
    /// Auto-DRS classified the window as overloaded.
    pub overloaded: bool,
    /// Auto-DRS classified the window as under budget.
    pub under_budget: bool,
    /// p95 game render work per frame in the window.
    pub p95_work_ns: u64,
    /// DRS scale at the end of the window.
    pub drs_scale_mille: u16,
    /// World loading / long `WaitGetPoses` gaps: the window does not count.
    pub loading: bool,
}

/// Where the ladder currently is.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LadderStage {
    /// Full rate, DRS limited to the ladder floor.
    Full,
    /// Half rate, DRS limited to the ladder floor.
    LockedHalf,
    /// Half rate, DRS free down to the user's minimum.
    LockedHalfDeep,
}

/// What `snail-vrclient` should apply.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PacingTarget {
    /// Pace `WaitGetPoses` at half the display rate.
    pub locked_half: bool,
    /// Lowest DRS scale Auto-DRS may use.
    pub drs_floor_mille: u16,
}

/// Mode + ladder state machine.
#[derive(Clone, Debug)]
pub struct PacingController {
    mode: SswMode,
    config: LadderConfig,
    stage: LadderStage,
    streak: u32,
    exit_elapsed_ns: u64,
}

impl PacingController {
    /// New controller at full rate.
    pub fn new(mode: SswMode, config: LadderConfig) -> Self {
        Self {
            mode,
            config,
            stage: LadderStage::Full,
            streak: 0,
            exit_elapsed_ns: 0,
        }
    }

    /// Active mode.
    pub const fn mode(&self) -> SswMode {
        self.mode
    }

    /// Ladder stage (meaningful in `adaptive`).
    pub const fn stage(&self) -> LadderStage {
        self.stage
    }

    /// Changes mode; the ladder restarts at full rate.
    pub fn set_mode(&mut self, mode: SswMode) {
        if mode != self.mode {
            self.mode = mode;
            self.reset();
        }
    }

    /// Updates the user's DRS range (settings 9/10) without resetting.
    pub fn set_drs_range(&mut self, min_mille: u16, max_mille: u16) {
        self.config.drs_min_mille = min_mille;
        self.config.drs_max_mille = max_mille;
    }

    fn reset(&mut self) {
        self.stage = LadderStage::Full;
        self.streak = 0;
        self.exit_elapsed_ns = 0;
    }

    /// Current target.
    pub fn target(&self) -> PacingTarget {
        let floor = self.config.effective_ladder_floor();
        let min = self.config.drs_min_mille;
        match self.mode {
            SswMode::Off | SswMode::Auto => PacingTarget {
                locked_half: false,
                drs_floor_mille: min,
            },
            SswMode::LockedHalf => PacingTarget {
                locked_half: true,
                drs_floor_mille: min,
            },
            SswMode::Adaptive => match self.stage {
                LadderStage::Full => PacingTarget {
                    locked_half: false,
                    drs_floor_mille: floor,
                },
                LadderStage::LockedHalf => PacingTarget {
                    locked_half: true,
                    drs_floor_mille: floor,
                },
                LadderStage::LockedHalfDeep => PacingTarget {
                    locked_half: true,
                    drs_floor_mille: min,
                },
            },
        }
    }

    /// Feeds one finished DRS window and returns the new target.
    pub fn on_window(&mut self, load: WindowLoad) -> PacingTarget {
        if self.mode != SswMode::Adaptive || load.loading {
            return self.target();
        }
        let floor = self.config.effective_ladder_floor();
        let at_floor = load.drs_scale_mille <= floor;
        match self.stage {
            LadderStage::Full => {
                self.streak = if load.overloaded && at_floor {
                    self.streak + 1
                } else {
                    0
                };
                if self.streak >= self.config.enter_windows {
                    self.stage = LadderStage::LockedHalf;
                    self.streak = 0;
                    self.exit_elapsed_ns = 0;
                }
            }
            LadderStage::LockedHalf => {
                self.streak = if load.overloaded && at_floor {
                    self.streak + 1
                } else {
                    0
                };
                if self.streak >= self.config.deep_windows {
                    self.stage = LadderStage::LockedHalfDeep;
                    self.streak = 0;
                    self.exit_elapsed_ns = 0;
                    return self.target();
                }
                let usage_ppm = u128::from(load.p95_work_ns) * 1_000_000
                    / u128::from(self.config.full_rate_budget_ns.max(1));
                let light = !load.overloaded
                    && load.drs_scale_mille >= self.config.drs_max_mille
                    && usage_ppm < u128::from(self.config.exit_usage_ppm);
                self.exit_elapsed_ns = if light {
                    self.exit_elapsed_ns.saturating_add(self.config.window_ns)
                } else {
                    0
                };
                if self.exit_elapsed_ns >= self.config.exit_hold_ns {
                    self.reset();
                }
            }
            LadderStage::LockedHalfDeep => {
                let recovering = load.under_budget && load.drs_scale_mille >= floor;
                self.streak = if recovering { self.streak + 1 } else { 0 };
                if self.streak >= self.config.recover_windows {
                    self.stage = LadderStage::LockedHalf;
                    self.streak = 0;
                }
            }
        }
        self.target()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> LadderConfig {
        // 72 Hz, 30-frame windows ≈ 0.417 s each.
        LadderConfig::for_refresh(72_000, 30, 500, 1_000)
    }

    fn load(overloaded: bool, scale: u16, p95_ms: f64) -> WindowLoad {
        WindowLoad {
            overloaded,
            under_budget: !overloaded,
            p95_work_ns: (p95_ms * 1e6) as u64,
            drs_scale_mille: scale,
            loading: false,
        }
    }

    #[test]
    fn non_adaptive_modes_are_fixed() {
        for (mode, locked) in [
            (SswMode::Off, false),
            (SswMode::Auto, false),
            (SswMode::LockedHalf, true),
        ] {
            let mut c = PacingController::new(mode, config());
            for _ in 0..10 {
                let t = c.on_window(load(true, 500, 30.0));
                assert_eq!(
                    t,
                    PacingTarget {
                        locked_half: locked,
                        drs_floor_mille: 500
                    }
                );
            }
        }
        assert_eq!(SswMode::from_setting(3), Some(SswMode::Adaptive));
        assert_eq!(SswMode::from_setting(4), None);
        assert_eq!(SswMode::DEFAULT, SswMode::Auto);
        assert!(!SswMode::Off.sends_fields() && SswMode::Auto.sends_fields());
    }

    #[test]
    fn ladder_goes_drs_then_half_rate_then_deep_drs() {
        let mut c = PacingController::new(SswMode::Adaptive, config());
        // Step 1: DRS may only go down to 800 ‰ while above it.
        assert_eq!(c.on_window(load(true, 900, 16.0)).drs_floor_mille, 800);
        assert_eq!(
            c.on_window(load(true, 850, 16.0)),
            PacingTarget {
                locked_half: false,
                drs_floor_mille: 800
            }
        );
        // Step 2: two overloaded windows at the floor engage locked_half.
        c.on_window(load(true, 800, 16.0));
        assert_eq!(
            c.on_window(load(true, 800, 16.0)),
            PacingTarget {
                locked_half: true,
                drs_floor_mille: 800
            }
        );
        assert_eq!(c.stage(), LadderStage::LockedHalf);
        // Step 3: still overloaded at the floor → DRS released to the minimum.
        c.on_window(load(true, 800, 30.0));
        assert_eq!(
            c.on_window(load(true, 800, 30.0)),
            PacingTarget {
                locked_half: true,
                drs_floor_mille: 500
            }
        );
        // Recovery: four under-budget windows at ≥ 800 ‰ re-arm the floor.
        for _ in 0..3 {
            assert_eq!(c.on_window(load(false, 850, 12.0)).drs_floor_mille, 500);
        }
        assert_eq!(c.on_window(load(false, 850, 12.0)).drs_floor_mille, 800);
        assert_eq!(c.stage(), LadderStage::LockedHalf);
    }

    #[test]
    fn leaves_half_rate_after_five_light_seconds_at_full_scale() {
        let mut c = PacingController::new(SswMode::Adaptive, config());
        c.on_window(load(true, 800, 16.0));
        c.on_window(load(true, 800, 16.0));
        assert_eq!(c.stage(), LadderStage::LockedHalf);
        // 13.9 ms budget at 72 Hz; 9 ms is ~65 % → light, but DRS below max does not count.
        for _ in 0..20 {
            c.on_window(load(false, 950, 9.0));
        }
        assert_eq!(c.stage(), LadderStage::LockedHalf);
        // 5 s of 416.67 ms windows at 1000 ‰ = 13 windows.
        let cfg = config();
        let needed = cfg.exit_hold_ns.div_ceil(cfg.window_ns) as usize;
        assert_eq!(needed, 13);
        for _ in 0..needed - 1 {
            c.on_window(load(false, 1_000, 9.0));
        }
        assert_eq!(c.stage(), LadderStage::LockedHalf);
        // A heavy window resets the hold.
        c.on_window(load(false, 1_000, 11.0));
        for _ in 0..needed - 1 {
            c.on_window(load(false, 1_000, 9.0));
        }
        assert_eq!(c.stage(), LadderStage::LockedHalf);
        assert_eq!(
            c.on_window(load(false, 1_000, 9.0)),
            PacingTarget {
                locked_half: false,
                drs_floor_mille: 800
            }
        );
    }

    #[test]
    fn loading_windows_do_not_count_and_mode_changes_reset() {
        let mut c = PacingController::new(SswMode::Adaptive, config());
        c.on_window(load(true, 800, 16.0));
        let mut loading = load(true, 800, 200.0);
        loading.loading = true;
        for _ in 0..10 {
            c.on_window(loading);
        }
        assert_eq!(c.stage(), LadderStage::Full);
        c.on_window(load(true, 800, 16.0));
        assert_eq!(c.stage(), LadderStage::LockedHalf);
        c.set_mode(SswMode::Auto);
        c.set_mode(SswMode::Adaptive);
        assert_eq!(c.stage(), LadderStage::Full);
        // The ladder floor never leaves the user's DRS range.
        let mut narrow = config();
        narrow.drs_min_mille = 900;
        assert_eq!(narrow.effective_ladder_floor(), 900);
        let mut c = PacingController::new(SswMode::Adaptive, config());
        c.set_drs_range(850, 1_000);
        assert_eq!(c.target().drs_floor_mille, 850);
    }
}
