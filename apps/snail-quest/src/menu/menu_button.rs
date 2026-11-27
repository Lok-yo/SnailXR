//! Gesture classifier for the left-controller Menu button (≡).
//!
//! This is the only place that decides what a Menu press was, so the in-VR
//! monitor toggle (`Tap`) and the space drag (`DragStart`/`DragEnd`/`DoubleTap`)
//! can never fight over the same press.
//!
//! | Input | Drag disabled | Drag enabled |
//! |---|---|---|
//! | Tap (pressed < `HOLD_MS`) | `Tap` on press | `Tap` once the double-tap window expires |
//! | Two taps (gap ≤ `DOUBLE_GAP_MS`) | two `Tap` | `DoubleTap` on the second press, no `Tap` |
//! | Hold ≥ `HOLD_MS` | nothing | `DragStart` … `DragEnd` on release, no `Tap` |
//!
//! With drag disabled the monitor answers instantly; with it enabled the price
//! of telling a tap from a double tap is at most `HOLD_MS + DOUBLE_GAP_MS`.

/// Presses shorter than this (drag enabled) or re-presses sooner than this
/// after a release (drag disabled) are switch bounce and are ignored.
pub(crate) const MIN_PRESS_MS: u64 = 20;
/// A press held at least this long becomes a drag (drag enabled).
pub(crate) const HOLD_MS: u64 = 250;
/// Longest gap between releasing the first tap and pressing the second one.
pub(crate) const DOUBLE_GAP_MS: u64 = 280;

/// How long the synthetic RESET level is held so the PC's pose loop cannot
/// miss its rising edge.
pub(crate) const RESET_HOLD_MS: u64 = 250;

const MS: u64 = 1_000_000;

/// What a Menu press turned out to be.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum MenuButtonEvent {
    /// A lone short press: toggles the in-VR monitor.
    Tap,
    /// Two short presses in a row (drag enabled): resets the dragged space.
    DoubleTap,
    /// The press became a hold (drag enabled): starts dragging.
    DragStart,
    /// The held press was released: stops dragging.
    DragEnd,
}

/// Up to two events can fall on one frame: a tap whose window just expired
/// followed by a fresh press that already counts for something else.
pub(crate) type MenuButtonEvents = [Option<MenuButtonEvent>; 2];

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
enum State {
    #[default]
    Idle,
    /// Pressed, not yet classified (drag enabled).
    Down { since: u64 },
    /// Held long enough: dragging until release.
    Dragging,
    /// Released after a short press; waiting for a possible second press.
    PendingTap { released_at: u64 },
    /// Pressed and already consumed (`DoubleTap` or drag-disabled `Tap`):
    /// ignored until released.
    Consumed,
}

/// Edge-triggered classifier fed once per frame.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct MenuButton {
    drag_enabled: bool,
    state: State,
    was_pressed: bool,
    last_release_ns: Option<u64>,
}

impl MenuButton {
    pub(crate) fn new(drag_enabled: bool) -> Self {
        Self {
            drag_enabled,
            ..Self::default()
        }
    }

    /// Turns the drag paths on or off. A change drops any gesture in flight
    /// (a press already down is swallowed until released).
    pub(crate) fn set_drag_enabled(&mut self, drag_enabled: bool, pressed: bool) {
        if self.drag_enabled != drag_enabled {
            self.drag_enabled = drag_enabled;
            self.reset(pressed);
        }
    }

    /// Back to idle (menu opened, session lost focus, controller gone).
    /// `pressed` is the button's current state: a press already down is
    /// swallowed until released instead of counting as a fresh one.
    pub(crate) fn reset(&mut self, pressed: bool) {
        *self = Self::new(self.drag_enabled);
        if pressed {
            self.state = State::Consumed;
            self.was_pressed = true;
        }
    }

    /// Feeds one frame of the button. `pressed` is the raw Menu state.
    pub(crate) fn update(&mut self, now_ns: u64, pressed: bool) -> MenuButtonEvents {
        let mut events: MenuButtonEvents = [None; 2];
        let mut push = |event: MenuButtonEvent| {
            let slot = if events[0].is_none() { 0 } else { 1 };
            events[slot] = Some(event);
        };

        // A pending tap whose window ran out becomes a plain tap first, so a
        // press arriving on the same frame starts a new gesture.
        if let State::PendingTap { released_at } = self.state {
            if now_ns < released_at || now_ns - released_at > DOUBLE_GAP_MS * MS {
                self.state = State::Idle;
                push(MenuButtonEvent::Tap);
            }
        }

        let rising = pressed && !self.was_pressed;
        let falling = !pressed && self.was_pressed;

        if rising {
            self.on_press(now_ns, &mut push);
        } else if falling {
            self.on_release(now_ns, &mut push);
        } else if pressed {
            if let State::Down { since } = self.state {
                if now_ns >= since && now_ns - since >= HOLD_MS * MS {
                    self.state = State::Dragging;
                    push(MenuButtonEvent::DragStart);
                }
            }
        }

        self.was_pressed = pressed;
        events
    }

    fn on_press(&mut self, now_ns: u64, push: &mut impl FnMut(MenuButtonEvent)) {
        if !self.drag_enabled {
            let bounced = self
                .last_release_ns
                .is_some_and(|last| now_ns >= last && now_ns - last < MIN_PRESS_MS * MS);
            self.state = State::Consumed;
            if !bounced {
                push(MenuButtonEvent::Tap);
            }
            return;
        }
        match self.state {
            State::PendingTap { released_at } => {
                let elapsed = now_ns.saturating_sub(released_at);
                if elapsed < MIN_PRESS_MS * MS {
                    return;
                }
                if elapsed <= DOUBLE_GAP_MS * MS {
                    self.state = State::Consumed;
                    push(MenuButtonEvent::DoubleTap);
                } else {
                    self.state = State::Down { since: now_ns };
                }
            }
            _ => self.state = State::Down { since: now_ns },
        }
    }

    fn on_release(&mut self, now_ns: u64, push: &mut impl FnMut(MenuButtonEvent)) {
        self.last_release_ns = Some(now_ns);
        match self.state {
            State::Down { since } => {
                if now_ns >= since && now_ns - since >= MIN_PRESS_MS * MS {
                    self.state = State::PendingTap {
                        released_at: now_ns,
                    };
                } else {
                    self.state = State::Idle;
                }
            }
            State::Dragging => {
                self.state = State::Idle;
                push(MenuButtonEvent::DragEnd);
            }
            State::Consumed => self.state = State::Idle,
            State::Idle | State::PendingTap { .. } => {}
        }
    }
}

/// The synthetic left-hand bits for the PC (`SPACE_DRAG_HOLD` while dragging,
/// `SPACE_DRAG_RESET` as a level for [`RESET_HOLD_MS`] after a double tap).
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct SpaceDragSignal {
    hold: bool,
    reset_started_ns: Option<u64>,
}

impl SpaceDragSignal {
    /// Follows the classifier's events of this frame.
    pub(crate) fn feed(&mut self, now_ns: u64, events: &MenuButtonEvents) {
        for event in events.iter().flatten() {
            match event {
                MenuButtonEvent::DragStart => self.hold = true,
                MenuButtonEvent::DragEnd => self.hold = false,
                MenuButtonEvent::DoubleTap => {
                    self.hold = false;
                    self.request_reset(now_ns);
                }
                MenuButtonEvent::Tap => {}
            }
        }
    }

    /// The drag stops (menu opened, focus lost, switch turned off): the world
    /// stays where it is.
    pub(crate) fn release(&mut self) {
        self.hold = false;
    }

    /// Drops any active hold and pending reset pulse (session ended or
    /// capability absent).
    pub(crate) fn clear(&mut self) {
        self.hold = false;
        self.reset_started_ns = None;
    }

    /// Asks the PC to put the world back (double tap, switch turned off).
    pub(crate) fn request_reset(&mut self, now_ns: u64) {
        self.reset_started_ns = Some(now_ns);
    }

    /// Bits to OR into the left controller's pressed buttons this frame.
    pub(crate) fn bits(&mut self, now_ns: u64) -> u16 {
        if self
            .reset_started_ns
            .is_some_and(|started| now_ns < started || now_ns - started >= RESET_HOLD_MS * MS)
        {
            self.reset_started_ns = None;
        }
        let mut bits = 0;
        if self.hold {
            bits |= snail_core::touch_plus_buttons::SPACE_DRAG_HOLD as u16;
        }
        if self.reset_started_ns.is_some() {
            bits |= snail_core::touch_plus_buttons::SPACE_DRAG_RESET as u16;
        }
        bits
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Feeds `(ms, pressed)` frames and collects every event with its time.
    fn run(button: &mut MenuButton, frames: &[(u64, bool)]) -> Vec<(u64, MenuButtonEvent)> {
        let mut out = Vec::new();
        for &(ms, pressed) in frames {
            for event in button.update(ms * MS, pressed).into_iter().flatten() {
                out.push((ms, event));
            }
        }
        out
    }

    #[test]
    fn drag_disabled_tap_fires_on_press_and_only_once() {
        let mut b = MenuButton::new(false);
        let events = run(
            &mut b,
            &[
                (0, true),
                (30, true),
                (500, true),
                (900, false),
                (1000, false),
            ],
        );
        assert_eq!(events, [(0, MenuButtonEvent::Tap)]);
    }

    #[test]
    fn drag_disabled_hold_and_two_taps() {
        let mut b = MenuButton::new(false);
        // A long hold is just one Tap on press, no drag events.
        let hold = run(&mut b, &[(0, true), (400, true), (800, false)]);
        assert_eq!(hold, [(0, MenuButtonEvent::Tap)]);
        // Two quick taps: two Tap events (opens then closes).
        let two = run(
            &mut b,
            &[(1000, true), (1060, false), (1200, true), (1260, false)],
        );
        assert_eq!(
            two,
            [(1000, MenuButtonEvent::Tap), (1200, MenuButtonEvent::Tap)]
        );
    }

    #[test]
    fn drag_disabled_ignores_bounce_after_release() {
        let mut b = MenuButton::new(false);
        let events = run(
            &mut b,
            &[(0, true), (50, false), (60, true), (70, false), (300, true)],
        );
        // 60 ms press comes 10 ms after the release at 50 ms: bounce.
        assert_eq!(
            events,
            [(0, MenuButtonEvent::Tap), (300, MenuButtonEvent::Tap)]
        );
    }

    #[test]
    fn drag_enabled_tap_waits_for_the_double_tap_window() {
        let mut b = MenuButton::new(true);
        let events = run(
            &mut b,
            &[
                (0, true),
                (60, false),
                (200, false),
                (340, false), // 280 ms after release: still inside the window
                (350, false), // 290 ms: expired
                (400, false),
            ],
        );
        assert_eq!(events, [(350, MenuButtonEvent::Tap)]);
    }

    #[test]
    fn drag_enabled_double_tap_fires_on_second_press_without_tap() {
        let mut b = MenuButton::new(true);
        let events = run(
            &mut b,
            &[
                (0, true),
                (60, false),
                (200, true),
                (260, true),
                (300, false),
                (900, false),
            ],
        );
        assert_eq!(events, [(200, MenuButtonEvent::DoubleTap)]);
    }

    #[test]
    fn drag_enabled_hold_starts_and_ends_a_drag_without_tap() {
        let mut b = MenuButton::new(true);
        let events = run(
            &mut b,
            &[
                (0, true),
                (100, true),
                (249, true),
                (250, true),
                (600, true),
                (800, false),
                (1500, false),
            ],
        );
        assert_eq!(
            events,
            [
                (250, MenuButtonEvent::DragStart),
                (800, MenuButtonEvent::DragEnd)
            ]
        );
    }

    #[test]
    fn drag_enabled_bounce_is_ignored() {
        let mut b = MenuButton::new(true);
        // A 10 ms glitch is shorter than MIN_PRESS_MS: nothing, not even a Tap.
        let events = run(&mut b, &[(0, true), (10, false), (500, false)]);
        assert!(events.is_empty());
    }

    #[test]
    fn drag_enabled_tap_then_new_press_after_window_gives_two_gestures() {
        let mut b = MenuButton::new(true);
        // The first tap expires on the very frame of the second press: Tap is
        // reported first, then the new press is classified on its own.
        let events = run(
            &mut b,
            &[
                (0, true),
                (60, false),
                (400, true),
                (700, true),
                (900, false),
            ],
        );
        assert_eq!(
            events,
            [
                (400, MenuButtonEvent::Tap),
                (700, MenuButtonEvent::DragStart),
                (900, MenuButtonEvent::DragEnd),
            ]
        );
    }

    #[test]
    fn reset_drops_a_pending_gesture() {
        let mut b = MenuButton::new(true);
        run(&mut b, &[(0, true), (60, false)]);
        b.reset(false);
        assert!(run(&mut b, &[(500, false), (900, false)]).is_empty());
        // A held press cut by a reset never produces DragEnd; the next press
        // starts from scratch.
        run(&mut b, &[(1000, true), (1300, true)]);
        b.reset(false);
        let events = run(&mut b, &[(1400, false), (1500, true), (1560, false)]);
        assert!(events.is_empty());
        assert_eq!(
            run(&mut b, &[(2000, false)]),
            [(2000, MenuButtonEvent::Tap)]
        );
    }

    #[test]
    fn reset_while_held_swallows_that_press() {
        let mut b = MenuButton::new(false);
        b.reset(true);
        let events = run(&mut b, &[(0, true), (100, true), (200, false), (300, true)]);
        assert_eq!(events, [(300, MenuButtonEvent::Tap)]);
    }

    #[test]
    fn signal_holds_during_a_drag_and_pulses_reset_after_a_double_tap() {
        let mut b = MenuButton::new(true);
        let mut sig = SpaceDragSignal::default();
        let mut bits_at = Vec::new();
        for (ms, pressed) in [
            (0, true),
            (100, true),
            (250, true),
            (400, true),
            (500, false),
            (600, true),
            (700, false),
            (800, true),
            (850, false),
        ] {
            let events = b.update(ms * MS, pressed);
            sig.feed(ms * MS, &events);
            bits_at.push((ms, sig.bits(ms * MS)));
        }
        let hold = snail_core::touch_plus_buttons::SPACE_DRAG_HOLD as u16;
        let reset = snail_core::touch_plus_buttons::SPACE_DRAG_RESET as u16;
        let at = |ms| bits_at.iter().find(|(t, _)| *t == ms).unwrap().1;
        assert_eq!(at(100), 0);
        assert_eq!(at(250), hold);
        assert_eq!(at(400), hold);
        assert_eq!(at(500), 0);
        // 600 -> 700 is a short tap and 800 a second press inside the window.
        assert_eq!(at(850), reset);
        assert_eq!(sig.bits(1_049 * MS), reset);
        assert_eq!(sig.bits(1_050 * MS), 0);
    }

    #[test]
    fn signal_release_drops_the_hold_and_a_manual_reset_pulses() {
        let mut sig = SpaceDragSignal::default();
        sig.feed(0, &[Some(MenuButtonEvent::DragStart), None]);
        assert_ne!(sig.bits(1), 0);
        sig.release();
        assert_eq!(sig.bits(2), 0);
        sig.request_reset(10 * MS);
        assert_ne!(sig.bits(11 * MS), 0);
        assert_eq!(sig.bits(300 * MS), 0);
    }

    #[test]
    fn switching_drag_on_or_off_drops_the_gesture_in_flight() {
        let mut b = MenuButton::new(true);
        run(&mut b, &[(0, true), (60, false)]);
        b.set_drag_enabled(false, false);
        // No pending Tap any more; the next press is an instant Tap.
        assert_eq!(run(&mut b, &[(500, true)]), [(500, MenuButtonEvent::Tap)]);
    }

    #[test]
    fn drag_enabled_release_bounce_is_ignored_and_still_taps() {
        let mut b = MenuButton::new(true);
        // Release at 60 ms, contact bounce 65..75 ms (< MIN_PRESS_MS after release):
        // must not trigger DoubleTap and must still emit Tap when the window expires.
        let events = run(
            &mut b,
            &[(0, true), (60, false), (65, true), (75, false), (400, false)],
        );
        assert_eq!(events, [(400, MenuButtonEvent::Tap)]);
    }

    #[test]
    fn signal_clear_drops_both_hold_and_reset() {
        let mut sig = SpaceDragSignal::default();
        sig.feed(0, &[Some(MenuButtonEvent::DragStart), None]);
        sig.request_reset(10 * MS);
        assert_ne!(sig.bits(20 * MS), 0);
        sig.clear();
        assert_eq!(sig.bits(30 * MS), 0);
    }
}
