//! Keeps the last decoded frame on screen while a stream generation switch settles (MB-3).
//!
//! A `StreamStart` (new resolution, codec or preset) bumps the decoder generation. Until the
//! decode sink has reconfigured MediaCodec and the first frame of the new generation has been
//! converted, nothing of the new generation is presentable, and the compositor used to fall back
//! to the `Local` clear (a dark flash). Instead, for at most [`HOLD_MAX`] we keep presenting the
//! last live decoded frame, which carries its own geometry and rendered pose (so it is drawn
//! with its own metadata, never the new generation's).
//!
//! Pure state machine: the caller passes the clock and the facts it already has.

use std::time::{Duration, Instant};

/// Longest time the previous generation's last frame is held.
pub(crate) const HOLD_MAX: Duration = Duration::from_millis(250);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum HoldSelection {
    /// The current generation has a presentable frame: show it.
    Ready,
    /// Switching: keep presenting the last decoded frame.
    Hold,
    /// Nothing to hold (no stream, never had a frame, or the hold expired): `Local`.
    Local,
}

/// Transition worth a log line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum HoldEvent {
    Started,
    /// `expired`: the hold hit [`HOLD_MAX`] before the new generation was ready.
    Ended {
        held: Duration,
        expired: bool,
    },
}

#[derive(Default)]
pub(crate) struct GenerationHold {
    /// A frame of this session has been presented (the live decoded frame is ours).
    had_ready: bool,
    hold_started: Option<Instant>,
    hold_expired: bool,
    event: Option<HoldEvent>,
}

impl GenerationHold {
    /// `active`: a stream generation is active. `ready`: the current generation has a
    /// presentable frame. `has_last_frame`: a previous frame id exists to fall back to.
    pub(crate) fn select(
        &mut self,
        now: Instant,
        active: bool,
        ready: bool,
        has_last_frame: bool,
    ) -> HoldSelection {
        if !active {
            // Stream over (disconnect, stop): the old frame must not outlive the session.
            self.had_ready = false;
            self.hold_started = None;
            self.hold_expired = false;
            self.event = None;
            return HoldSelection::Local;
        }
        if ready {
            if let Some(started) = self.hold_started.take() {
                let held = now.saturating_duration_since(started);
                self.event = Some(HoldEvent::Ended {
                    held,
                    expired: self.hold_expired,
                });
            }
            self.hold_expired = false;
            self.had_ready = true;
            return HoldSelection::Ready;
        }
        if !(self.had_ready && has_last_frame) {
            self.hold_started = None;
            self.hold_expired = false;
            return HoldSelection::Local;
        }
        let started = match self.hold_started {
            Some(started) => started,
            None => {
                self.hold_started = Some(now);
                self.hold_expired = false;
                self.event = Some(HoldEvent::Started);
                now
            }
        };
        if now.saturating_duration_since(started) < HOLD_MAX {
            HoldSelection::Hold
        } else {
            self.hold_expired = true;
            HoldSelection::Local
        }
    }

    pub(crate) fn take_event(&mut self) -> Option<HoldEvent> {
        self.event.take()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(base: Instant, n: u64) -> Instant {
        base + Duration::from_millis(n)
    }

    #[test]
    fn never_holds_before_a_frame_was_shown() {
        let t0 = Instant::now();
        let mut hold = GenerationHold::default();
        assert_eq!(hold.select(t0, true, false, false), HoldSelection::Local);
        // Stale frame id from an earlier session but nothing shown in this one.
        assert_eq!(
            hold.select(ms(t0, 5), true, false, true),
            HoldSelection::Local
        );
        assert_eq!(hold.take_event(), None);
    }

    #[test]
    fn holds_during_switch_then_shows_new_generation() {
        let t0 = Instant::now();
        let mut hold = GenerationHold::default();
        assert_eq!(hold.select(t0, true, true, true), HoldSelection::Ready);
        assert_eq!(hold.take_event(), None);
        assert_eq!(
            hold.select(ms(t0, 10), true, false, true),
            HoldSelection::Hold
        );
        assert_eq!(hold.take_event(), Some(HoldEvent::Started));
        assert_eq!(
            hold.select(ms(t0, 100), true, false, true),
            HoldSelection::Hold
        );
        assert_eq!(hold.take_event(), None);
        assert_eq!(
            hold.select(ms(t0, 150), true, true, true),
            HoldSelection::Ready
        );
        assert_eq!(
            hold.take_event(),
            Some(HoldEvent::Ended {
                held: Duration::from_millis(140),
                expired: false
            })
        );
    }

    #[test]
    fn hold_expires_after_the_cap_and_stays_local() {
        let t0 = Instant::now();
        let mut hold = GenerationHold::default();
        hold.select(t0, true, true, true);
        assert_eq!(
            hold.select(ms(t0, 10), true, false, true),
            HoldSelection::Hold
        );
        assert_eq!(
            hold.select(ms(t0, 259), true, false, true),
            HoldSelection::Hold
        );
        assert_eq!(
            hold.select(ms(t0, 260), true, false, true),
            HoldSelection::Local
        );
        assert_eq!(
            hold.select(ms(t0, 900), true, false, true),
            HoldSelection::Local
        );
        // Late first frame of the new generation recovers and reports the expiry.
        assert_eq!(
            hold.select(ms(t0, 1000), true, true, true),
            HoldSelection::Ready
        );
        assert!(matches!(
            hold.take_event(),
            Some(HoldEvent::Ended { expired: true, .. })
        ));
    }

    #[test]
    fn a_new_episode_gets_a_fresh_budget() {
        let t0 = Instant::now();
        let mut hold = GenerationHold::default();
        hold.select(t0, true, true, true);
        assert_eq!(
            hold.select(ms(t0, 10), true, false, true),
            HoldSelection::Hold
        );
        assert_eq!(
            hold.select(ms(t0, 400), true, true, true),
            HoldSelection::Ready
        );
        assert_eq!(
            hold.select(ms(t0, 500), true, false, true),
            HoldSelection::Hold
        );
        assert_eq!(
            hold.select(ms(t0, 740), true, false, true),
            HoldSelection::Hold
        );
        assert_eq!(
            hold.select(ms(t0, 750), true, false, true),
            HoldSelection::Local
        );
    }

    #[test]
    fn inactive_stream_never_holds_and_forgets_the_old_frame() {
        let t0 = Instant::now();
        let mut hold = GenerationHold::default();
        hold.select(t0, true, true, true);
        assert_eq!(
            hold.select(ms(t0, 10), false, false, true),
            HoldSelection::Local
        );
        // New session starts: the stale frame of the old one must not be held.
        assert_eq!(
            hold.select(ms(t0, 3000), true, false, true),
            HoldSelection::Local
        );
    }

    #[test]
    fn missing_last_frame_means_local() {
        let t0 = Instant::now();
        let mut hold = GenerationHold::default();
        hold.select(t0, true, true, true);
        assert_eq!(
            hold.select(ms(t0, 10), true, false, false),
            HoldSelection::Local
        );
    }

    #[test]
    fn recovering_before_falling_back_to_local_is_not_marked_expired() {
        let t0 = Instant::now();
        let mut hold = GenerationHold::default();
        hold.select(t0, true, true, true);
        assert_eq!(
            hold.select(ms(t0, 10), true, false, true),
            HoldSelection::Hold
        );
        // Ready arrives right on the cap without ever returning HoldSelection::Local.
        assert_eq!(
            hold.select(ms(t0, 260), true, true, true),
            HoldSelection::Ready
        );
        assert_eq!(
            hold.take_event(),
            Some(HoldEvent::Ended {
                held: Duration::from_millis(250),
                expired: false
            })
        );
    }
}
