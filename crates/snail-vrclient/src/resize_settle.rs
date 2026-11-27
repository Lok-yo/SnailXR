//! Resize-settle window (MB-3).
//!
//! When VRChat/Unity changes the eye render-target size (new render scale, new stream
//! resolution), it recreates its textures and the first one or two `Submit` textures at the new
//! size are still unpainted (uninitialised memory, seen as grey). Copying them verbatim would
//! encode and stream a grey frame.
//!
//! This is a pure state machine, with no clock or I/O of its own (the caller passes monotonic
//! nanoseconds). For each eye it detects "the submitted texture size differs from the last one"
//! and answers [`SettleDecision::Skip`] for the first [`SETTLE_FRAMES`] submissions at the new
//! size (at most [`SETTLE_MAX_NS`] after the first skipped one). The caller still returns
//! success to the game; it just does not enqueue `SubmitEye`, so the PC server keeps the last
//! good pair (its `reuse_eyes` path) and the headset keeps the last decoded frame.
//!
//! The change is detected on the submitted texture itself, not on the server's recommended-size
//! feedback: after the feedback VRChat keeps submitting old-size (good) frames until it has
//! processed the settings event, so a window armed by the feedback would be burnt on valid frames.

/// Frames (per eye) skipped at the new size.
pub const SETTLE_FRAMES: u32 = 2;
/// Upper bound of the window, from the first skipped frame.
pub const SETTLE_MAX_NS: u64 = 100_000_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SettleDecision {
    /// Enqueue `SubmitEye` as usual.
    Forward,
    /// Accept the `Submit` (return success to the game) but do not enqueue `SubmitEye`.
    Skip,
}

/// Emitted once when a window closes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SettleReport {
    pub skipped: u32,
    pub from: (u32, u32),
    pub to: (u32, u32),
}

impl SettleReport {
    pub fn log_line(&self) -> String {
        format!(
            "resize settle: skipped {} frames ({}x{} -> {}x{})",
            self.skipped, self.from.0, self.from.1, self.to.0, self.to.1
        )
    }
}

#[derive(Clone, Copy, Debug)]
struct Window {
    from: (u32, u32),
    to: (u32, u32),
    started_ns: u64,
    skipped: u32,
}

#[derive(Default)]
struct EyeSettle {
    last_size: Option<(u32, u32)>,
    window: Option<Window>,
}

impl EyeSettle {
    fn on_submit(
        &mut self,
        size: (u32, u32),
        now_ns: u64,
    ) -> (SettleDecision, Option<SettleReport>) {
        let mut report = None;
        if let Some(w) = self.window {
            if size == w.to {
                let expired = now_ns.saturating_sub(w.started_ns) >= SETTLE_MAX_NS;
                if w.skipped >= SETTLE_FRAMES || expired {
                    self.window = None;
                    return (SettleDecision::Forward, Some(w.report()));
                }
                if let Some(w) = self.window.as_mut() {
                    w.skipped += 1;
                }
                return (SettleDecision::Skip, None);
            }
            // Size changed again before the window closed: report the old one and start anew.
            self.window = None;
            report = Some(w.report());
        }
        match self.last_size {
            Some(prev) if prev != size => {
                self.last_size = Some(size);
                self.window = Some(Window {
                    from: prev,
                    to: size,
                    started_ns: now_ns,
                    skipped: 1,
                });
                (SettleDecision::Skip, report)
            }
            _ => {
                self.last_size = Some(size);
                (SettleDecision::Forward, report)
            }
        }
    }
}

impl Window {
    fn report(&self) -> SettleReport {
        SettleReport {
            skipped: self.skipped,
            from: self.from,
            to: self.to,
        }
    }
}

/// One window per eye, so a frame is skipped on both eyes or neither.
#[derive(Default)]
pub struct ResizeSettle {
    eyes: [EyeSettle; 2],
}

impl ResizeSettle {
    /// Decides what to do with a scene eye submission of `size` (texture width, height).
    /// The report (if any) is returned for eye 0 only, so it is logged once per resize.
    pub fn on_submit(
        &mut self,
        eye: u8,
        size: (u32, u32),
        now_ns: u64,
    ) -> (SettleDecision, Option<SettleReport>) {
        let idx = usize::from(eye.min(1));
        let (decision, report) = self.eyes[idx].on_submit(size, now_ns);
        (decision, if idx == 0 { report } else { None })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: (u32, u32) = (1440, 1584);
    const B: (u32, u32) = (2016, 2208);
    const MS: u64 = 1_000_000;

    #[test]
    fn first_submission_and_steady_state_forward() {
        let mut s = ResizeSettle::default();
        for i in 0..10 {
            let (d, r) = s.on_submit(0, A, i * 11 * MS);
            assert_eq!(d, SettleDecision::Forward);
            assert!(r.is_none());
        }
    }

    #[test]
    fn skips_exactly_settle_frames_then_forwards_and_reports_once() {
        let mut s = ResizeSettle::default();
        assert_eq!(s.on_submit(0, A, 0).0, SettleDecision::Forward);
        let mut t = 11 * MS;
        let mut skipped = 0;
        let mut reports = Vec::new();
        for _ in 0..6 {
            let (d, r) = s.on_submit(0, B, t);
            if d == SettleDecision::Skip {
                skipped += 1;
            } else {
                // Forwarded: the window is already closed.
                assert!(skipped > 0);
            }
            reports.extend(r);
            t += 11 * MS;
        }
        assert_eq!(skipped, SETTLE_FRAMES);
        assert_eq!(
            reports,
            vec![SettleReport {
                skipped: SETTLE_FRAMES,
                from: A,
                to: B
            }]
        );
        assert_eq!(
            reports[0].log_line(),
            "resize settle: skipped 2 frames (1440x1584 -> 2016x2208)"
        );
    }

    #[test]
    fn window_expires_by_time() {
        let mut s = ResizeSettle::default();
        s.on_submit(0, A, 0);
        // First frame at the new size opens the window (skip 1).
        assert_eq!(s.on_submit(0, B, 10 * MS).0, SettleDecision::Skip);
        // Next frame arrives after the cap (slow game): forwarded with only 1 skipped.
        let (d, r) = s.on_submit(0, B, 10 * MS + SETTLE_MAX_NS);
        assert_eq!(d, SettleDecision::Forward);
        assert_eq!(r.unwrap().skipped, 1);
        // And the window does not reopen.
        assert_eq!(
            s.on_submit(0, B, 10 * MS + SETTLE_MAX_NS + 11 * MS).0,
            SettleDecision::Forward
        );
    }

    #[test]
    fn just_under_the_cap_still_skips() {
        let mut s = ResizeSettle::default();
        s.on_submit(0, A, 0);
        s.on_submit(0, B, 0);
        let (d, _) = s.on_submit(0, B, SETTLE_MAX_NS - 1);
        assert_eq!(d, SettleDecision::Skip);
    }

    #[test]
    fn eyes_are_independent_and_report_only_for_eye_zero() {
        let mut s = ResizeSettle::default();
        s.on_submit(0, A, 0);
        s.on_submit(1, A, 0);
        assert_eq!(s.on_submit(0, B, MS).0, SettleDecision::Skip);
        assert_eq!(s.on_submit(1, B, MS).0, SettleDecision::Skip);
        assert_eq!(s.on_submit(0, B, 12 * MS).0, SettleDecision::Skip);
        assert_eq!(s.on_submit(1, B, 12 * MS).0, SettleDecision::Skip);
        let (d0, r0) = s.on_submit(0, B, 23 * MS);
        let (d1, r1) = s.on_submit(1, B, 23 * MS);
        assert_eq!((d0, d1), (SettleDecision::Forward, SettleDecision::Forward));
        assert!(r0.is_some());
        assert!(r1.is_none());
    }

    #[test]
    fn change_during_window_reports_and_restarts() {
        let mut s = ResizeSettle::default();
        s.on_submit(0, A, 0);
        assert_eq!(s.on_submit(0, B, MS).0, SettleDecision::Skip);
        let (d, r) = s.on_submit(0, A, 12 * MS);
        assert_eq!(d, SettleDecision::Skip);
        assert_eq!(
            r,
            Some(SettleReport {
                skipped: 1,
                from: A,
                to: B
            })
        );
        assert_eq!(s.on_submit(0, A, 23 * MS).0, SettleDecision::Skip);
        let (d, r) = s.on_submit(0, A, 34 * MS);
        assert_eq!(d, SettleDecision::Forward);
        assert_eq!(
            r,
            Some(SettleReport {
                skipped: 2,
                from: B,
                to: A
            })
        );
    }

    #[test]
    fn same_size_resubmission_after_window_never_skips() {
        let mut s = ResizeSettle::default();
        s.on_submit(0, A, 0);
        for i in 1..=3 {
            s.on_submit(0, B, i * 11 * MS);
        }
        for i in 4..20 {
            assert_eq!(s.on_submit(0, B, i * 11 * MS).0, SettleDecision::Forward);
        }
    }
}
