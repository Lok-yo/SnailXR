//! Laser pointer state: which hand points, trigger as the click, thumbstick
//! as the scroll wheel.

use snail_core::ControllerInputSnapshot;

/// Trigger pull that presses (with hysteresis down to [`TRIGGER_RELEASE`]).
const TRIGGER_PRESS: f32 = 0.6;
const TRIGGER_RELEASE: f32 = 0.4;
/// Thumbstick dead zone for scrolling.
const SCROLL_DEAD_ZONE: f32 = 0.25;
/// List rows per second at full deflection.
const SCROLL_ROWS_PER_SECOND: f32 = 8.0;

pub(crate) const LEFT: usize = 0;
pub(crate) const RIGHT: usize = 1;

/// Pointer buttons for one frame.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct PointerButtons {
    /// Hand casting the laser (`LEFT` or `RIGHT`).
    pub hand: usize,
    /// Trigger held (the "mouse button").
    pub primary: bool,
    /// Rows to scroll this frame; positive moves the content up.
    pub scroll: f32,
}

/// Per-hand trigger latch with the same 0.6 / 0.4 hysteresis as [`LaserPointer`].
///
/// Used by two-handed keyboard and bubble interaction so either hand can press
/// and release independently without switching a single active laser hand.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct TriggerLatch {
    pressed: bool,
}

impl TriggerLatch {
    /// Updates the latch with `trigger` (`0.0..=1.0`), returning
    /// `(is_pressed, rising_edge)`.
    pub(crate) fn update(&mut self, trigger: f32) -> (bool, bool) {
        let was = self.pressed;
        self.pressed = if self.pressed {
            trigger > TRIGGER_RELEASE
        } else {
            trigger >= TRIGGER_PRESS
        };
        (self.pressed, self.pressed && !was)
    }

    pub(crate) fn reset(&mut self) {
        self.pressed = false;
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct LaserPointer {
    hand: usize,
    primary: bool,
    /// After switching hands, the trigger that switched must be released
    /// before it can click.
    wait_release: bool,
}

impl Default for LaserPointer {
    fn default() -> Self {
        Self {
            hand: RIGHT,
            primary: false,
            wait_release: false,
        }
    }
}

impl LaserPointer {
    /// Currently active pointer hand (`LEFT` or `RIGHT`).
    pub(crate) fn hand(&self) -> usize {
        self.hand
    }

    /// True while a recently switched or armed trigger must be released before
    /// it may click again.
    pub(crate) fn waiting_for_release(&self) -> bool {
        self.wait_release
    }

    /// Clears the button state (menu closed).
    pub(crate) fn release(&mut self) {
        self.primary = false;
        self.wait_release = false;
    }

    /// Requires any currently held trigger to be released before it can click
    /// (used when opening the menu so a held trigger does not immediately
    /// press or drag widgets under the laser).
    pub(crate) fn arm_after_release(&mut self) {
        self.primary = false;
        self.wait_release = true;
    }

    /// `aim_available` says which hands have a located aim pose this frame.
    pub(crate) fn update(
        &mut self,
        inputs: [Option<ControllerInputSnapshot>; 2],
        aim_available: [bool; 2],
        dt_seconds: f32,
    ) -> PointerButtons {
        self.update_with_lock(inputs, aim_available, dt_seconds, false)
    }

    /// Like [`Self::update`], but when `lock_hand` is true (e.g. while dragging
    /// the desktop mouse button) the active hand cannot be stolen by the other
    /// controller.
    pub(crate) fn update_with_lock(
        &mut self,
        inputs: [Option<ControllerInputSnapshot>; 2],
        aim_available: [bool; 2],
        dt_seconds: f32,
        lock_hand: bool,
    ) -> PointerButtons {
        let trigger = |hand: usize| inputs[hand].map_or(0.0, |input| input.trigger);
        let other = 1 - self.hand;
        // Pull the other trigger (or lose the current hand) to switch, like
        // the Quest home laser. The switching pull does not click.
        let switch = !lock_hand
            && aim_available[other]
            && (!aim_available[self.hand] || (!self.primary && trigger(other) >= TRIGGER_PRESS));
        if switch {
            self.hand = other;
            self.primary = false;
            self.wait_release = trigger(other) >= TRIGGER_RELEASE;
        }
        let pull = trigger(self.hand);
        if self.wait_release {
            self.wait_release = pull > TRIGGER_RELEASE;
        } else if self.primary {
            self.primary = pull > TRIGGER_RELEASE;
        } else {
            self.primary = pull >= TRIGGER_PRESS;
        }
        let stick = inputs[self.hand].map_or(0.0, |input| input.thumbstick[1]);
        let deflection = ((stick.abs() - SCROLL_DEAD_ZONE) / (1.0 - SCROLL_DEAD_ZONE)).max(0.0);
        let dt = if dt_seconds.is_finite() {
            dt_seconds.clamp(0.0, 0.1)
        } else {
            0.0
        };
        PointerButtons {
            hand: self.hand,
            primary: self.primary,
            // Stick down shows what is below: content moves up (positive).
            scroll: -stick.signum() * deflection * SCROLL_ROWS_PER_SECOND * dt,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hands(left_trigger: f32, right_trigger: f32) -> [Option<ControllerInputSnapshot>; 2] {
        let hand = |trigger| {
            Some(ControllerInputSnapshot {
                trigger,
                ..ControllerInputSnapshot::ZERO
            })
        };
        [hand(left_trigger), hand(right_trigger)]
    }

    #[test]
    fn trigger_has_hysteresis() {
        let mut pointer = LaserPointer::default();
        let both = [true, true];
        assert!(!pointer.update(hands(0.0, 0.5), both, 0.01).primary);
        assert!(pointer.update(hands(0.0, 0.65), both, 0.01).primary);
        assert!(pointer.update(hands(0.0, 0.45), both, 0.01).primary);
        assert!(!pointer.update(hands(0.0, 0.35), both, 0.01).primary);
    }

    #[test]
    fn other_trigger_switches_hands_without_clicking() {
        let mut pointer = LaserPointer::default();
        let both = [true, true];
        let switched = pointer.update(hands(0.9, 0.0), both, 0.01);
        assert_eq!((switched.hand, switched.primary), (LEFT, false));
        assert!(!pointer.update(hands(0.9, 0.0), both, 0.01).primary);
        assert!(!pointer.update(hands(0.1, 0.0), both, 0.01).primary);
        assert!(pointer.update(hands(0.9, 0.0), both, 0.01).primary);
        // While the left trigger is held, the right one cannot steal the laser.
        let held = pointer.update(hands(0.9, 0.9), both, 0.01);
        assert_eq!((held.hand, held.primary), (LEFT, true));
    }

    #[test]
    fn losing_the_pointing_hand_moves_the_laser() {
        let mut pointer = LaserPointer::default();
        let moved = pointer.update(hands(0.0, 0.0), [true, false], 0.01);
        assert_eq!(moved.hand, LEFT);
        // Neither hand: keep the last one.
        assert_eq!(
            pointer.update([None, None], [false, false], 0.01).hand,
            LEFT
        );
    }

    #[test]
    fn thumbstick_scrolls_with_a_dead_zone() {
        let mut pointer = LaserPointer::default();
        let stick = |y| {
            [
                None,
                Some(ControllerInputSnapshot {
                    thumbstick: [0.0, y],
                    ..ControllerInputSnapshot::ZERO
                }),
            ]
        };
        assert_eq!(pointer.update(stick(0.2), [false, true], 0.1).scroll, 0.0);
        let down = pointer.update(stick(-1.0), [false, true], 0.1).scroll;
        assert!((down - 0.8).abs() < 1e-5, "{down}");
        let up = pointer.update(stick(1.0), [false, true], 0.1).scroll;
        assert!((up + 0.8).abs() < 1e-5, "{up}");
        // A long hitch does not jump a whole page.
        let capped = pointer.update(stick(-1.0), [false, true], 2.0).scroll;
        assert!((capped - 0.8).abs() < 1e-5);
    }

    #[test]
    fn trigger_latch_has_hysteresis_and_lock_prevents_hand_switch() {
        let mut latch = TriggerLatch::default();
        assert_eq!(latch.update(0.5), (false, false));
        assert_eq!(latch.update(0.65), (true, true));
        assert_eq!(latch.update(0.45), (true, false));
        assert_eq!(latch.update(0.35), (false, false));

        let mut pointer = LaserPointer::default();
        // Locked on RIGHT even if LEFT pulls trigger or RIGHT aim is unavailable.
        let locked = pointer.update_with_lock(hands(0.9, 0.8), [true, false], 0.01, true);
        assert_eq!((locked.hand, locked.primary), (RIGHT, true));
    }
}
