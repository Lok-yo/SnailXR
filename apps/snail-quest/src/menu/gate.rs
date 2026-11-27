//! Controller input forwarded to the PC around the menu.
//!
//! - Menu closed: input passes through unchanged.
//! - Menu open: the PC sees both controllers neutral (nothing pressed, sticks
//!   centred). The frame the hold gesture fires is already neutral, so the
//!   game receives "B released" exactly then.
//! - After closing: every control that was still held stays masked until the
//!   user lets go of it, so neither the B that closed the menu nor the
//!   trigger that clicked ✕ leaks into the game as a fresh press.
//!
//! - Watch (BUB-7): while the laser of a hand points at the controller
//!   watch, only that hand's trigger is held back (and stays masked until
//!   released, like above); the rest of its input reaches the game.
//!
//! - Hidden buttons (MB-1): the left Menu button belongs to SnailXR while the
//!   overlay is supported, so it is stripped from every forwarded input.
//!
//! Controller poses are not touched; only buttons and axes are.

use snail_core::{touch_plus_buttons, ControllerInputSnapshot};

/// Analog value under which a masked trigger or grip counts as released.
const ANALOG_RELEASED: f32 = 0.05;
/// Stick deflection under which a masked thumbstick counts as centred.
const STICK_CENTRED: f32 = 0.2;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct HandMask {
    buttons: u16,
    touched: u16,
    trigger: bool,
    grip: bool,
    thumbstick: bool,
}

impl HandMask {
    #[cfg(test)]
    fn is_empty(self) -> bool {
        self == Self::default()
    }

    /// Everything currently held on `input`.
    fn held(input: &ControllerInputSnapshot) -> Self {
        Self {
            buttons: input.buttons_pressed,
            touched: input.buttons_touched,
            trigger: input.trigger >= ANALOG_RELEASED,
            grip: input.grip >= ANALOG_RELEASED,
            thumbstick: stick_deflected(input.thumbstick),
        }
    }

    /// Drops the parts the user has released.
    fn release(&mut self, input: &ControllerInputSnapshot) {
        let held = Self::held(input);
        self.buttons &= held.buttons;
        self.touched &= held.touched;
        self.trigger &= held.trigger;
        self.grip &= held.grip;
        self.thumbstick &= held.thumbstick;
    }

    fn apply(self, mut input: ControllerInputSnapshot) -> ControllerInputSnapshot {
        input.buttons_pressed &= !self.buttons;
        input.buttons_touched &= !self.touched;
        if self.trigger {
            input.trigger = 0.0;
            input.buttons_pressed &= !(touch_plus_buttons::TRIGGER_CLICK as u16);
            input.buttons_touched &= !(touch_plus_buttons::TRIGGER_CLICK as u16);
        }
        if self.grip {
            input.grip = 0.0;
            input.buttons_pressed &= !(touch_plus_buttons::GRIP_CLICK as u16);
            input.buttons_touched &= !(touch_plus_buttons::GRIP_CLICK as u16);
        }
        if self.thumbstick {
            input.thumbstick = [0.0; 2];
        }
        input
    }
}

fn stick_deflected(stick: [f32; 2]) -> bool {
    stick[0] * stick[0] + stick[1] * stick[1] >= STICK_CENTRED * STICK_CENTRED
}

/// What one controller may send this frame.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) enum HandGate {
    /// Everything passes (minus controls still masked).
    #[default]
    Open,
    /// The trigger is held back (the laser is on the watch).
    Trigger,
    /// Nothing passes: the controller reads neutral.
    Blocked,
}

/// Decides what the PC receives each frame.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct InputGate {
    masks: [HandMask; 2],
    /// Buttons the game never sees (e.g. Menu while the overlay owns it),
    /// whether or not they are held. Unlike `masks` this is a standing rule.
    hidden_buttons: u16,
}

impl InputGate {
    /// Sets the buttons removed from every forwarded input (0 for none).
    pub(crate) fn set_hidden_buttons(&mut self, buttons: u16) {
        self.hidden_buttons = buttons;
    }

    /// Input to publish for `raw` (`[left, right]`) this frame.
    pub(crate) fn forward(
        &mut self,
        raw: [Option<ControllerInputSnapshot>; 2],
        menu_open: bool,
    ) -> [Option<ControllerInputSnapshot>; 2] {
        self.forward_per_hand(raw, [menu_open, menu_open])
    }

    /// Input to publish for `raw` (`[left, right]`) with independent blocking
    /// per controller (e.g. blocking only the hand(s) aiming at or grabbing
    /// the in-VR desktop overlay).
    pub(crate) fn forward_per_hand(
        &mut self,
        raw: [Option<ControllerInputSnapshot>; 2],
        blocked: [bool; 2],
    ) -> [Option<ControllerInputSnapshot>; 2] {
        self.forward_gated(
            raw,
            blocked.map(|blocked| {
                if blocked {
                    HandGate::Blocked
                } else {
                    HandGate::Open
                }
            }),
        )
    }

    /// Input to publish for `raw` (`[left, right]`) with a [`HandGate`] per
    /// controller.
    pub(crate) fn forward_gated(
        &mut self,
        raw: [Option<ControllerInputSnapshot>; 2],
        gates: [HandGate; 2],
    ) -> [Option<ControllerInputSnapshot>; 2] {
        let mut forwarded = [None; 2];
        for (hand, input) in raw.into_iter().enumerate() {
            let Some(input) = input else {
                // Hand gone (asleep, out of tracking): nothing is held anymore.
                self.masks[hand] = HandMask::default();
                continue;
            };
            match gates[hand] {
                HandGate::Blocked => {
                    self.masks[hand] = HandMask::held(&input);
                    forwarded[hand] = Some(ControllerInputSnapshot::ZERO);
                }
                HandGate::Trigger => {
                    self.masks[hand].release(&input);
                    // Only latch the trigger into the post-watch mask if it is
                    // actually pulled on this frame, so hovering the watch with
                    // a released trigger never swallows a fresh off-watch pull.
                    self.masks[hand].trigger |= HandMask::held(&input).trigger;
                    let mut mask = self.masks[hand];
                    mask.trigger = true;
                    forwarded[hand] = Some(self.hide(mask.apply(input)));
                }
                HandGate::Open => {
                    self.masks[hand].release(&input);
                    forwarded[hand] = Some(self.hide(self.masks[hand].apply(input)));
                }
            }
        }
        forwarded
    }

    fn hide(&self, mut input: ControllerInputSnapshot) -> ControllerInputSnapshot {
        input.buttons_pressed &= !self.hidden_buttons;
        input.buttons_touched &= !self.hidden_buttons;
        input
    }

    /// True while some control is still masked after the menu closed.
    #[cfg(test)]
    pub(crate) fn is_masking(&self) -> bool {
        self.masks.iter().any(|mask| !mask.is_empty())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const B: u16 = touch_plus_buttons::B as u16;
    const A: u16 = touch_plus_buttons::A as u16;
    const TRIGGER: u16 = touch_plus_buttons::TRIGGER_CLICK as u16;

    fn right(pressed: u16, trigger: f32) -> [Option<ControllerInputSnapshot>; 2] {
        [
            Some(ControllerInputSnapshot::ZERO),
            Some(ControllerInputSnapshot {
                buttons_pressed: pressed,
                buttons_touched: pressed,
                trigger,
                grip: 0.0,
                thumbstick: [0.0, 0.0],
            }),
        ]
    }

    #[test]
    fn closed_menu_forwards_input_unchanged() {
        let mut gate = InputGate::default();
        let raw = right(A | B, 0.4);
        assert_eq!(gate.forward(raw, false), raw);
        assert!(!gate.is_masking());
    }

    #[test]
    fn open_menu_sends_neutral_controllers_including_b_released() {
        let mut gate = InputGate::default();
        // B held while the gesture counts: the game still sees it.
        assert_eq!(
            gate.forward(right(B, 0.0), false)[1]
                .unwrap()
                .buttons_pressed,
            B
        );
        // The frame the menu opens, B is reported released.
        let open = gate.forward(right(B, 0.9), true);
        assert_eq!(open, [Some(ControllerInputSnapshot::ZERO); 2]);
    }

    #[test]
    fn controls_held_when_closing_stay_masked_until_released() {
        let mut gate = InputGate::default();
        gate.forward(right(B | TRIGGER, 0.9), true);
        // Closed, but B (hold-to-close) and trigger (clicked ✕) are still held.
        let still = gate.forward(right(B | TRIGGER | A, 0.9), false)[1].unwrap();
        assert_eq!(still.buttons_pressed, A, "A was pressed after closing");
        assert_eq!(still.trigger, 0.0);
        assert!(gate.is_masking());
        // Release B only: trigger stays masked, B is no longer pressed anyway.
        let partial = gate.forward(right(TRIGGER, 0.8), false)[1].unwrap();
        assert_eq!(partial.buttons_pressed, 0);
        assert_eq!(partial.trigger, 0.0);
        // Release the trigger: from now on everything passes through.
        gate.forward(right(0, 0.0), false);
        assert!(!gate.is_masking());
        let fresh = gate.forward(right(B | TRIGGER, 0.9), false)[1].unwrap();
        assert_eq!(fresh.buttons_pressed, B | TRIGGER);
        assert_eq!(fresh.trigger, 0.9);
    }

    #[test]
    fn sticks_and_grips_are_masked_until_centred() {
        let mut gate = InputGate::default();
        let mut raw = right(0, 0.0);
        raw[0] = Some(ControllerInputSnapshot {
            grip: 1.0,
            thumbstick: [0.0, 0.9],
            ..ControllerInputSnapshot::ZERO
        });
        gate.forward(raw, true);
        let masked = gate.forward(raw, false)[0].unwrap();
        assert_eq!((masked.grip, masked.thumbstick), (0.0, [0.0, 0.0]));
        raw[0] = Some(ControllerInputSnapshot {
            grip: 0.0,
            thumbstick: [0.1, 0.1],
            ..ControllerInputSnapshot::ZERO
        });
        gate.forward(raw, false);
        assert!(!gate.is_masking());
    }

    #[test]
    fn hidden_buttons_never_reach_the_game_but_other_buttons_do() {
        const MENU: u16 = touch_plus_buttons::MENU as u16;
        const Y: u16 = touch_plus_buttons::Y as u16;
        let mut gate = InputGate::default();
        let raw = [
            Some(ControllerInputSnapshot {
                buttons_pressed: MENU | Y,
                buttons_touched: MENU | Y,
                ..ControllerInputSnapshot::ZERO
            }),
            Some(ControllerInputSnapshot::ZERO),
        ];
        // Not hidden: Menu passes as before.
        assert_eq!(
            gate.forward(raw, false)[0].unwrap().buttons_pressed,
            MENU | Y
        );
        gate.set_hidden_buttons(MENU);
        for gates in [[HandGate::Open; 2], [HandGate::Trigger, HandGate::Open]] {
            let out = gate.forward_gated(raw, gates)[0].unwrap();
            assert_eq!((out.buttons_pressed, out.buttons_touched), (Y, Y));
        }
        // Held while the standing rule is on, released, and the rule lifted:
        // nothing stays latched in the per-hand mask.
        gate.set_hidden_buttons(0);
        assert!(!gate.is_masking());
        assert_eq!(
            gate.forward(raw, false)[0].unwrap().buttons_pressed,
            MENU | Y
        );
    }

    #[test]
    fn a_missing_hand_clears_its_mask_and_stays_missing() {
        let mut gate = InputGate::default();
        gate.forward(right(B, 0.0), true);
        let forwarded = gate.forward([None, None], false);
        assert_eq!(forwarded, [None, None]);
        assert!(!gate.is_masking());
    }

    #[test]
    fn per_hand_blocking_only_gates_the_aiming_hand() {
        let mut gate = InputGate::default();
        let raw = [
            Some(ControllerInputSnapshot {
                buttons_pressed: A,
                trigger: 0.8,
                ..ControllerInputSnapshot::ZERO
            }),
            Some(ControllerInputSnapshot {
                buttons_pressed: B,
                trigger: 0.9,
                ..ControllerInputSnapshot::ZERO
            }),
        ];
        // Right hand aiming at screen -> blocked; left hand aiming away -> passes through.
        let out = gate.forward_per_hand(raw, [false, true]);
        assert_eq!(out[0], raw[0]);
        assert_eq!(out[1], Some(ControllerInputSnapshot::ZERO));
        // Right hand aims away while still holding B/trigger -> masked until released.
        let out2 = gate.forward_per_hand(raw, [false, false]);
        assert_eq!(out2[0], raw[0]);
        assert_eq!(out2[1].unwrap().buttons_pressed, 0);
        assert_eq!(out2[1].unwrap().trigger, 0.0);
    }

    #[test]
    fn watch_gate_holds_back_only_the_trigger_until_released() {
        let mut gate = InputGate::default();
        let left = |pressed: u16, trigger: f32| {
            [
                Some(ControllerInputSnapshot {
                    buttons_pressed: pressed,
                    trigger,
                    thumbstick: [0.0, 0.8],
                    ..ControllerInputSnapshot::ZERO
                }),
                Some(ControllerInputSnapshot::ZERO),
            ]
        };
        let gates = [HandGate::Trigger, HandGate::Open];
        // Pressing on the watch: the game sees the stick and A, not the trigger.
        let on_watch = gate.forward_gated(left(A | TRIGGER, 0.9), gates)[0].unwrap();
        assert_eq!(on_watch.buttons_pressed, A);
        assert_eq!(on_watch.trigger, 0.0);
        assert_eq!(on_watch.thumbstick, [0.0, 0.8]);
        // The laser leaves the watch with the trigger still held: masked.
        let open = [HandGate::Open; 2];
        let left_watch = gate.forward_gated(left(TRIGGER, 0.9), open)[0].unwrap();
        assert_eq!((left_watch.buttons_pressed, left_watch.trigger), (0, 0.0));
        // Released, then pressed again off the watch: it reaches the game.
        gate.forward_gated(left(0, 0.0), open);
        assert!(!gate.is_masking());
        let fresh = gate.forward_gated(left(TRIGGER, 0.7), open)[0].unwrap();
        assert_eq!((fresh.buttons_pressed, fresh.trigger), (TRIGGER, 0.7));

        // Hovering the watch with the trigger released must NOT latch the mask
        // onto a subsequent off-watch pull.
        gate.forward_gated(left(0, 0.0), gates);
        assert!(!gate.is_masking());
        let immediate_off_watch = gate.forward_gated(left(TRIGGER, 0.8), open)[0].unwrap();
        assert_eq!(
            (immediate_off_watch.buttons_pressed, immediate_off_watch.trigger),
            (TRIGGER, 0.8)
        );

        // Capacitive touch bits on the masked trigger are cleared too.
        let touched = [
            Some(ControllerInputSnapshot {
                buttons_pressed: TRIGGER,
                buttons_touched: TRIGGER | A,
                trigger: 0.9,
                ..ControllerInputSnapshot::ZERO
            }),
            Some(ControllerInputSnapshot::ZERO),
        ];
        let masked_touch = gate.forward_gated(touched, gates)[0].unwrap();
        assert_eq!(masked_touch.buttons_touched, A);
    }
}
