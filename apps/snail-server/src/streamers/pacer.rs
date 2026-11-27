//! Picks which game frames become spectator frames (60 fps by default) with
//! a time accumulator, so the rate does not drift whatever the headset rate.

/// Spectator frame rate.
pub const SPECTATOR_FPS: u32 = 60;

/// Frames this early are still taken (absorbs presentation jitter).
const EARLY_NS: u64 = 2_000_000;

/// Decimation state.
#[derive(Clone, Copy, Debug)]
pub struct SpectatorPacer {
    period_ns: u64,
    early_ns: u64,
    next_ns: Option<u64>,
    last_ns: Option<u64>,
}

impl SpectatorPacer {
    /// Pacer for `fps` frames per second.
    pub fn new(fps: u32) -> Self {
        let period_ns = 1_000_000_000 / u64::from(fps.max(1));
        Self {
            period_ns,
            early_ns: EARLY_NS.min(period_ns / 4),
            next_ns: None,
            last_ns: None,
        }
    }

    /// Restarts (pause, resume, new stream).
    pub fn reset(&mut self) {
        self.next_ns = None;
        self.last_ns = None;
    }

    /// Whether the game frame at `now_ns` becomes a spectator frame.
    pub fn take(&mut self, now_ns: u64) -> bool {
        if let Some(last) = self.last_ns {
            if now_ns < last {
                self.reset();
            } else if now_ns == last {
                return false;
            }
        }
        self.last_ns = Some(now_ns);
        match self.next_ns {
            Some(next) if now_ns.saturating_add(self.early_ns) < next => false,
            Some(next) => {
                // Behind by more than a period (a hitch): restart from now.
                self.next_ns = Some(if now_ns > next.saturating_add(self.period_ns) {
                    now_ns.saturating_add(self.period_ns)
                } else {
                    next.saturating_add(self.period_ns)
                });
                true
            }
            None => {
                self.next_ns = Some(now_ns.saturating_add(self.period_ns));
                true
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn taken(source_hz: u64, seconds: u64) -> usize {
        let mut pacer = SpectatorPacer::new(SPECTATOR_FPS);
        let period = 1_000_000_000 / source_hz;
        (0..source_hz * seconds)
            .filter(|i| pacer.take(1_000_000 + i * period))
            .count()
    }

    #[test]
    fn decimates_common_headset_rates_to_sixty() {
        for hz in [72, 80, 90, 120] {
            let n = taken(hz, 10);
            assert!((598..=602).contains(&n), "{hz} Hz -> {n}");
        }
    }

    #[test]
    fn slower_sources_pass_every_frame() {
        assert_eq!(taken(45, 10), 450);
        assert_eq!(taken(60, 10), 600);
    }

    #[test]
    fn hitches_do_not_cause_bursts() {
        let mut pacer = SpectatorPacer::new(60);
        assert!(pacer.take(0));
        assert!(pacer.take(1_000_000_000));
        assert!(!pacer.take(1_000_000_000 + 11_000_000));
        assert!(pacer.take(1_000_000_000 + 16_000_000));
    }
}
