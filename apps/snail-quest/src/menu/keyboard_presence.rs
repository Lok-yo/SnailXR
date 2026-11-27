//! Presence state machine for the virtual keyboard and its collapsed bubble
//! (PR #67, `KEYBOARD_BUBBLE_PLAN.md`).
//!
//! Pure logic running on the XR thread:
//! `Shown` ──hide──▶ `Hiding` (220 ms) ──▶ `Hidden` (floating bubble)
//! ──tap──▶ `Showing` (260 ms, bubble reabsorbs in 120 ms) ──▶ `Shown`.
//!
//! Mid-animation `hide()` / `show()` calls invert from the current progress
//! without any visual jump. Only `Shown` accepts key presses; only `Hidden`
//! accepts bubble taps.

use snail_ui::motion::{idle_float, Spring, SpringParams};

/// Duration of the keyboard fade-out toward the bubble (seconds).
pub(crate) const HIDE_DURATION_S: f32 = 0.220;
/// Duration of the keyboard fade-in from the bubble (seconds).
pub(crate) const SHOW_DURATION_S: f32 = 0.260;
/// Duration of the bubble shrinking away when tapped (seconds).
pub(crate) const BUBBLE_REABSORB_S: f32 = 0.120;
/// Minimum keyboard scale during fade when layer opacity is supported.
pub(crate) const HIDE_MIN_SCALE_WITH_OPACITY: f32 = 0.90;
/// Minimum keyboard scale when the runtime lacks layer opacity (stronger
/// shrink keeps the motion legible without alpha).
pub(crate) const HIDE_MIN_SCALE_NO_OPACITY: f32 = 0.25;
/// Bubble scale factor while hovered by a controller laser.
pub(crate) const BUBBLE_HOVER_SCALE: f32 = 1.12;

/// Pop-in spring for the bubble: snappy arrival with a gentle overshoot.
const BUBBLE_POP_SPRING: SpringParams = SpringParams::new(3.2, 0.50);
/// Initial non-zero scale when the bubble spawns so the quad is valid on its
/// first frame and grows smoothly from tiny to full size.
const BUBBLE_POP_START_SCALE: f32 = 0.10;
/// Deterministic seed for `snail_ui::motion::idle_float`.
const BUBBLE_FLOAT_ID: u32 = 0x4B42_4442;

/// Per-frame visual transform of the keyboard quad.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct KeyboardVisualTransform {
    /// Uniform scale factor applied to the keyboard quad (`min_scale..=1.0`).
    pub scale: f32,
    /// Position blend toward the bubble anchor (`0.0` = keyboard, `1.0` = bubble).
    pub slide: f32,
    /// Layer opacity (`0.0..=1.0`).
    pub opacity: f32,
}

/// Per-frame visual transform of the collapsed keyboard bubble quad.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct BubbleVisualTransform {
    /// Scale relative to the bubble's base diameter.
    pub scale: f32,
    /// Layer opacity (`0.0..=1.0`).
    pub opacity: f32,
    /// Local-plane idle float offset `[dx, dy]` in metres (`+y` up).
    pub float_offset: [f32; 2],
    /// Whether the bubble texture should paint its accent hover ring.
    pub hovered: bool,
}

/// Result of advancing [`KeyboardPresence`] by one frame.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct PresenceFrame {
    pub keyboard: Option<KeyboardVisualTransform>,
    pub bubble: Option<BubbleVisualTransform>,
    /// True only while fully `Shown` (keys cannot be pressed during transitions).
    pub accepts_keyboard_input: bool,
    /// True only while `Hidden` (bubble cannot be double-tapped while reabsorbing).
    pub accepts_bubble_input: bool,
}

#[derive(Clone, Copy, Debug)]
enum State {
    Shown,
    Hiding {
        elapsed: f32,
    },
    Hidden {
        pop: Spring,
        hover: Spring,
        hovered: bool,
    },
    Showing {
        elapsed: f32,
        bubble_start_scale: f32,
        bubble_hovered: bool,
    },
}

/// Manages visibility and transition animations between the virtual keyboard
/// and its corner bubble.
#[derive(Clone, Copy, Debug)]
pub(crate) struct KeyboardPresence {
    state: State,
    reduce_motion: bool,
}

impl Default for KeyboardPresence {
    fn default() -> Self {
        Self::new()
    }
}

impl KeyboardPresence {
    pub(crate) fn new() -> Self {
        Self {
            state: State::Shown,
            reduce_motion: false,
        }
    }

    pub(crate) fn set_reduce_motion(&mut self, reduce_motion: bool) {
        self.reduce_motion = reduce_motion;
    }

    pub(crate) fn is_showing_or_shown(&self) -> bool {
        matches!(self.state, State::Shown | State::Showing { .. })
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn is_shown(&self) -> bool {
        matches!(self.state, State::Shown)
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn is_hidden(&self) -> bool {
        matches!(self.state, State::Hidden { .. })
    }

    /// Snaps straight to `Shown` without playing a transition animation.
    pub(crate) fn show_immediate(&mut self) {
        self.state = State::Shown;
    }

    /// Finishes any in-flight transition cleanly (used when the host desktop
    /// screen closes so nothing animates invisibly or stays mid-fade).
    pub(crate) fn snap_settled(&mut self) {
        match self.state {
            State::Shown | State::Showing { .. } => self.state = State::Shown,
            State::Hiding { .. } | State::Hidden { .. } => {
                self.state = State::Hidden {
                    pop: Spring::at_rest(BUBBLE_POP_SPRING, 1.0),
                    hover: Spring::at_rest(SpringParams::HOVER, 1.0),
                    hovered: false,
                };
            }
        }
    }

    /// Starts fading the keyboard out toward the bubble. Calling while mid-show
    /// reverses smoothly from the current visual progress.
    pub(crate) fn hide(&mut self) {
        match self.state {
            State::Shown => {
                self.state = State::Hiding { elapsed: 0.0 };
            }
            State::Showing { elapsed, .. } => {
                let shown_p = (elapsed / SHOW_DURATION_S).clamp(0.0, 1.0);
                let ease_out = 1.0 - (1.0 - shown_p) * (1.0 - shown_p);
                // Match current opacity `ease_out == 1 - t^2` -> `t = sqrt(1 - ease_out)`.
                let hide_p = (1.0 - ease_out).max(0.0).sqrt();
                self.state = State::Hiding {
                    elapsed: hide_p * HIDE_DURATION_S,
                };
            }
            State::Hiding { .. } | State::Hidden { .. } => {}
        }
    }

    /// Starts expanding the keyboard back from the bubble. Calling while
    /// mid-hide reverses smoothly from the current visual progress.
    pub(crate) fn show(&mut self, now: f64) {
        match self.state {
            State::Hidden {
                pop,
                hover,
                hovered,
            } => {
                let pop_s = if self.reduce_motion {
                    1.0
                } else {
                    pop.value(now).max(0.0)
                };
                let hover_s = if self.reduce_motion {
                    if hovered {
                        BUBBLE_HOVER_SCALE
                    } else {
                        1.0
                    }
                } else {
                    hover.value(now)
                };
                self.state = State::Showing {
                    elapsed: 0.0,
                    bubble_start_scale: (pop_s * hover_s).max(0.0),
                    bubble_hovered: hovered,
                };
            }
            State::Hiding { elapsed } => {
                let hide_p = (elapsed / HIDE_DURATION_S).clamp(0.0, 1.0);
                let hide_ease = hide_p * hide_p;
                // Match current opacity `1 - hide_ease == 1 - (1 - t)^2` -> `t = 1 - sqrt(hide_ease)`.
                let show_p = (1.0 - hide_ease.sqrt()).clamp(0.0, 1.0);
                self.state = State::Showing {
                    elapsed: show_p * SHOW_DURATION_S,
                    bubble_start_scale: 0.0,
                    bubble_hovered: false,
                };
            }
            State::Shown | State::Showing { .. } => {}
        }
    }

    /// Toggles between shown and hidden, returning `true` if now showing.
    pub(crate) fn toggle(&mut self, now: f64) -> bool {
        if self.is_showing_or_shown() {
            self.hide();
            false
        } else {
            self.show(now);
            true
        }
    }

    /// Updates whether any controller laser is currently hovering the bubble.
    pub(crate) fn set_bubble_hovered(&mut self, hovered: bool, now: f64) {
        if let State::Hidden {
            hover,
            hovered: current,
            ..
        } = &mut self.state
        {
            if *current != hovered {
                *current = hovered;
                let target = if hovered { BUBBLE_HOVER_SCALE } else { 1.0 };
                if self.reduce_motion {
                    hover.snap(target);
                } else {
                    hover.set_target(target, now);
                }
            }
        }
    }

    /// Advances the presence state machine by `dt` seconds at display time `now`.
    pub(crate) fn step(&mut self, dt: f32, now: f64, opacity_supported: bool) -> PresenceFrame {
        let dt = if dt.is_finite() && dt > 0.0 { dt } else { 0.0 };
        let min_scale = if opacity_supported {
            HIDE_MIN_SCALE_WITH_OPACITY
        } else {
            HIDE_MIN_SCALE_NO_OPACITY
        };

        match self.state {
            State::Shown => Self::shown_frame(),
            State::Hiding { ref mut elapsed } => {
                *elapsed += dt;
                if *elapsed >= HIDE_DURATION_S {
                    let mut pop = Spring::at_rest(BUBBLE_POP_SPRING, BUBBLE_POP_START_SCALE);
                    if self.reduce_motion {
                        pop.snap(1.0);
                    } else {
                        pop.set_target(1.0, now);
                    }
                    self.state = State::Hidden {
                        pop,
                        hover: Spring::at_rest(SpringParams::HOVER, 1.0),
                        hovered: false,
                    };
                    self.sample_hidden(now)
                } else {
                    let p = (*elapsed / HIDE_DURATION_S).clamp(0.0, 1.0);
                    let ease_in = p * p;
                    PresenceFrame {
                        keyboard: Some(KeyboardVisualTransform {
                            scale: 1.0 - (1.0 - min_scale) * ease_in,
                            slide: ease_in,
                            opacity: (1.0 - ease_in).clamp(0.0, 1.0),
                        }),
                        bubble: None,
                        accepts_keyboard_input: false,
                        accepts_bubble_input: false,
                    }
                }
            }
            State::Hidden { .. } => self.sample_hidden(now),
            State::Showing {
                ref mut elapsed,
                bubble_start_scale,
                bubble_hovered,
            } => {
                *elapsed += dt;
                if *elapsed >= SHOW_DURATION_S {
                    self.state = State::Shown;
                    Self::shown_frame()
                } else {
                    let p = (*elapsed / SHOW_DURATION_S).clamp(0.0, 1.0);
                    let inv = 1.0 - p;
                    let ease_out = 1.0 - inv * inv;
                    let bubble = (bubble_start_scale > 0.0 && *elapsed < BUBBLE_REABSORB_S)
                        .then(|| {
                            let bp = (*elapsed / BUBBLE_REABSORB_S).clamp(0.0, 1.0);
                            let b_ease = bp * bp;
                            let scale = bubble_start_scale * (1.0 - b_ease);
                            let opacity = 1.0 - b_ease;
                            BubbleVisualTransform {
                                scale,
                                opacity,
                                float_offset: [0.0, 0.0],
                                hovered: bubble_hovered,
                            }
                        })
                        .filter(|b| b.scale > 0.01 && b.opacity > 0.01);
                    PresenceFrame {
                        keyboard: Some(KeyboardVisualTransform {
                            scale: min_scale + (1.0 - min_scale) * ease_out,
                            slide: 1.0 - ease_out,
                            opacity: ease_out.clamp(0.0, 1.0),
                        }),
                        bubble,
                        accepts_keyboard_input: false,
                        accepts_bubble_input: false,
                    }
                }
            }
        }
    }

    fn shown_frame() -> PresenceFrame {
        PresenceFrame {
            keyboard: Some(KeyboardVisualTransform {
                scale: 1.0,
                slide: 0.0,
                opacity: 1.0,
            }),
            bubble: None,
            accepts_keyboard_input: true,
            accepts_bubble_input: false,
        }
    }

    fn sample_hidden(&self, now: f64) -> PresenceFrame {
        let State::Hidden {
            pop,
            hover,
            hovered,
        } = self.state
        else {
            unreachable!();
        };
        let (pop_scale, hover_scale, float_offset, breath) = if self.reduce_motion {
            (
                1.0,
                if hovered { BUBBLE_HOVER_SCALE } else { 1.0 },
                [0.0, 0.0],
                1.0,
            )
        } else {
            let pop_scale = pop.value(now).max(BUBBLE_POP_START_SCALE);
            let hover_scale = hover.value(now);
            let hover_progress =
                ((hover_scale - 1.0) / (BUBBLE_HOVER_SCALE - 1.0)).clamp(0.0, 1.0);
            let float = idle_float(BUBBLE_FLOAT_ID, now, 1.0 - hover_progress);
            (
                pop_scale,
                hover_scale,
                [float.offset.x, -float.offset.y],
                float.breath,
            )
        };
        PresenceFrame {
            keyboard: None,
            bubble: Some(BubbleVisualTransform {
                scale: (pop_scale * hover_scale * breath).max(0.01),
                opacity: 1.0,
                float_offset,
                hovered,
            }),
            accepts_keyboard_input: false,
            accepts_bubble_input: true,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hide_fades_over_220ms_then_pops_bubble_and_show_reverses_in_260ms() {
        let mut p = KeyboardPresence::new();
        let mut now = 10.0;

        let shown = p.step(0.01, now, true);
        assert!(shown.accepts_keyboard_input);
        assert!(!shown.accepts_bubble_input);
        assert_eq!(shown.keyboard.unwrap().opacity, 1.0);
        assert!(shown.bubble.is_none());

        // Start hiding: keyboard immediately stops accepting input and fades out.
        p.hide();
        now += 0.110;
        let mid_hide = p.step(0.110, now, true);
        assert!(!mid_hide.accepts_keyboard_input);
        assert!(!mid_hide.accepts_bubble_input);
        let kbd = mid_hide.keyboard.unwrap();
        assert!(kbd.opacity > 0.5 && kbd.opacity < 1.0, "ease-in: {kbd:?}");
        assert!(kbd.scale < 1.0 && kbd.scale > HIDE_MIN_SCALE_WITH_OPACITY);
        assert!(kbd.slide > 0.0 && kbd.slide < 1.0);
        assert!(mid_hide.bubble.is_none());

        // Reach 220 ms: keyboard gone, bubble appears and accepts input.
        now += 0.115;
        let hidden = p.step(0.115, now, true);
        assert!(p.is_hidden());
        assert!(!hidden.accepts_keyboard_input);
        assert!(hidden.accepts_bubble_input);
        assert!(hidden.keyboard.is_none());
        assert!(hidden.bubble.is_some());

        // Bubble pops in with spring overshoot above 1.0.
        let mut peak_scale = 0.0_f32;
        for _ in 0..60 {
            now += 0.01;
            let f = p.step(0.01, now, true);
            peak_scale = peak_scale.max(f.bubble.unwrap().scale);
        }
        assert!(
            peak_scale > 1.05,
            "bubble pop spring should bounce slightly: peak={peak_scale}"
        );

        // Hover grows bubble toward 1.12.
        p.set_bubble_hovered(true, now);
        now += 0.5;
        let hovered = p.step(0.01, now, true).bubble.unwrap();
        assert!(hovered.hovered);
        assert!(
            (hovered.scale - BUBBLE_HOVER_SCALE).abs() < 0.03,
            "{hovered:?}"
        );

        // Tap bubble -> show: bubble reabsorbs in 120 ms, keyboard fades in over 260 ms.
        p.show(now);
        now += 0.06;
        let early_show = p.step(0.06, now, true);
        assert!(!early_show.accepts_keyboard_input);
        assert!(!early_show.accepts_bubble_input);
        assert!(early_show.keyboard.unwrap().opacity > 0.0);
        assert!(early_show.bubble.is_some(), "bubble still reabsorbing at 60 ms");

        now += 0.08;
        let mid_show = p.step(0.08, now, true);
        assert!(mid_show.bubble.is_none(), "bubble gone after 120 ms");
        assert!(mid_show.keyboard.unwrap().opacity > early_show.keyboard.unwrap().opacity);

        now += 0.14;
        let back = p.step(0.14, now, true);
        assert!(p.is_shown());
        assert!(back.accepts_keyboard_input);
        assert_eq!(back.keyboard.unwrap().opacity, 1.0);
        assert_eq!(back.keyboard.unwrap().slide, 0.0);
        assert!(back.bubble.is_none());
    }

    #[test]
    fn mid_animation_inversion_keeps_opacity_continuous() {
        let mut p = KeyboardPresence::new();
        let mut now = 5.0;
        p.hide();
        now += 0.11;
        let hiding = p.step(0.11, now, true).keyboard.unwrap();

        // Invert mid-hide -> show: opacity must not jump.
        p.show(now);
        let inverted = p.step(0.0, now, true).keyboard.unwrap();
        assert!(
            (hiding.opacity - inverted.opacity).abs() < 1e-4,
            "opacity jumped on hide->show: {} vs {}",
            hiding.opacity,
            inverted.opacity
        );

        // Advance slightly then invert back show -> hide.
        now += 0.05;
        let showing = p.step(0.05, now, true).keyboard.unwrap();
        p.hide();
        let back_hide = p.step(0.0, now, true).keyboard.unwrap();
        assert!(
            (showing.opacity - back_hide.opacity).abs() < 1e-4,
            "opacity jumped on show->hide: {} vs {}",
            showing.opacity,
            back_hide.opacity
        );
    }

    #[test]
    fn reduce_motion_disables_float_and_bounce_while_keeping_fade() {
        let mut p = KeyboardPresence::new();
        p.set_reduce_motion(true);
        let mut now = 20.0;
        p.hide();
        now += 0.11;
        let fading = p.step(0.11, now, true);
        assert!(
            fading.keyboard.unwrap().opacity < 1.0 && fading.keyboard.unwrap().opacity > 0.0,
            "fade transition stays active under reduce_motion"
        );
        now += 0.12;
        let hidden = p.step(0.12, now, true).bubble.unwrap();
        assert_eq!(hidden.scale, 1.0, "no pop-in bounce under reduce_motion");
        assert_eq!(hidden.float_offset, [0.0, 0.0], "no idle float");

        p.set_bubble_hovered(true, now);
        let hovered = p.step(0.01, now + 0.01, true).bubble.unwrap();
        assert_eq!(hovered.scale, BUBBLE_HOVER_SCALE);
        assert_eq!(hovered.float_offset, [0.0, 0.0]);
    }

    #[test]
    fn no_opacity_extension_uses_deeper_shrink_curve() {
        let mut p = KeyboardPresence::new();
        p.hide();
        let with_alpha = {
            let mut a = p;
            a.step(0.18, 1.0, true).keyboard.unwrap()
        };
        let without_alpha = p.step(0.18, 1.0, false).keyboard.unwrap();
        assert!(
            without_alpha.scale < with_alpha.scale,
            "without opacity support, keyboard shrinks further: {} vs {}",
            without_alpha.scale,
            with_alpha.scale
        );
    }
}
