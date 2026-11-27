//! Full US QWERTY virtual keyboard (`KEYBOARD_V1`, RFC-0009), supporting
//! simultaneous two-handed typing (PR #68) and a collapsed liquid bubble
//! painter (PR #67).
//!
//! Renders to a 1440×480 `snail_ui::Canvas` (and 192×192 bubble canvas) on the
//! menu background thread and hit-tests laser rays on the XR thread. Modifiers
//! (`Shift`, `Ctrl`, `Alt`, `Win`) are sticky one-shot toggles shared between
//! both hands so shortcuts (`Ctrl+C`, `Alt+Tab`, capitals) work smoothly with
//! one or two controllers.

use snail_ui::{
    draw_icon, Align, Appearance, Canvas, Color, Fonts, GooField, GooShape, Icon, Point, Rect,
    TextStyle, Theme, Weight,
};

/// Keyboard quad texture dimensions (3:1 aspect ratio).
pub(crate) const KEYBOARD_WIDTH: u32 = 1440;
pub(crate) const KEYBOARD_HEIGHT: u32 = 480;
pub(crate) const KEYBOARD_ASPECT: f32 = KEYBOARD_WIDTH as f32 / KEYBOARD_HEIGHT as f32;
/// Collapsed keyboard bubble texture dimensions (square).
pub(crate) const KEYBOARD_BUBBLE_SIZE: u32 = 192;

// Linux evdev key codes (<linux/input-event-codes.h>).
pub(crate) const KEY_ESC: u16 = 1;
pub(crate) const KEY_1: u16 = 2;
pub(crate) const KEY_2: u16 = 3;
pub(crate) const KEY_3: u16 = 4;
pub(crate) const KEY_4: u16 = 5;
pub(crate) const KEY_5: u16 = 6;
pub(crate) const KEY_6: u16 = 7;
pub(crate) const KEY_7: u16 = 8;
pub(crate) const KEY_8: u16 = 9;
pub(crate) const KEY_9: u16 = 10;
pub(crate) const KEY_0: u16 = 11;
pub(crate) const KEY_MINUS: u16 = 12;
pub(crate) const KEY_EQUAL: u16 = 13;
pub(crate) const KEY_BACKSPACE: u16 = 14;
pub(crate) const KEY_TAB: u16 = 15;
pub(crate) const KEY_Q: u16 = 16;
pub(crate) const KEY_W: u16 = 17;
pub(crate) const KEY_E: u16 = 18;
pub(crate) const KEY_R: u16 = 19;
pub(crate) const KEY_T: u16 = 20;
pub(crate) const KEY_Y: u16 = 21;
pub(crate) const KEY_U: u16 = 22;
pub(crate) const KEY_I: u16 = 23;
pub(crate) const KEY_O: u16 = 24;
pub(crate) const KEY_P: u16 = 25;
pub(crate) const KEY_LEFTBRACE: u16 = 26;
pub(crate) const KEY_RIGHTBRACE: u16 = 27;
pub(crate) const KEY_ENTER: u16 = 28;
pub(crate) const KEY_LEFTCTRL: u16 = 29;
pub(crate) const KEY_A: u16 = 30;
pub(crate) const KEY_S: u16 = 31;
pub(crate) const KEY_D: u16 = 32;
pub(crate) const KEY_F: u16 = 33;
pub(crate) const KEY_G: u16 = 34;
pub(crate) const KEY_H: u16 = 35;
pub(crate) const KEY_J: u16 = 36;
pub(crate) const KEY_K: u16 = 37;
pub(crate) const KEY_L: u16 = 38;
pub(crate) const KEY_SEMICOLON: u16 = 39;
pub(crate) const KEY_APOSTROPHE: u16 = 40;
pub(crate) const KEY_GRAVE: u16 = 41;
pub(crate) const KEY_LEFTSHIFT: u16 = 42;
pub(crate) const KEY_BACKSLASH: u16 = 43;
pub(crate) const KEY_Z: u16 = 44;
pub(crate) const KEY_X: u16 = 45;
pub(crate) const KEY_C: u16 = 46;
pub(crate) const KEY_V: u16 = 47;
pub(crate) const KEY_B: u16 = 48;
pub(crate) const KEY_N: u16 = 49;
pub(crate) const KEY_M: u16 = 50;
pub(crate) const KEY_COMMA: u16 = 51;
pub(crate) const KEY_DOT: u16 = 52;
pub(crate) const KEY_SLASH: u16 = 53;
pub(crate) const KEY_RIGHTSHIFT: u16 = 54;
pub(crate) const KEY_LEFTALT: u16 = 56;
pub(crate) const KEY_SPACE: u16 = 57;
pub(crate) const KEY_CAPSLOCK: u16 = 58;
pub(crate) const KEY_F1: u16 = 59;
pub(crate) const KEY_F2: u16 = 60;
pub(crate) const KEY_F3: u16 = 61;
pub(crate) const KEY_F4: u16 = 62;
pub(crate) const KEY_F5: u16 = 63;
pub(crate) const KEY_F6: u16 = 64;
pub(crate) const KEY_F7: u16 = 65;
pub(crate) const KEY_F8: u16 = 66;
pub(crate) const KEY_F9: u16 = 67;
pub(crate) const KEY_F10: u16 = 68;
pub(crate) const KEY_F11: u16 = 87;
pub(crate) const KEY_F12: u16 = 88;
pub(crate) const KEY_RIGHTCTRL: u16 = 97;
pub(crate) const KEY_SYSRQ: u16 = 99;
pub(crate) const KEY_RIGHTALT: u16 = 100;
pub(crate) const KEY_HOME: u16 = 102;
pub(crate) const KEY_UP: u16 = 103;
pub(crate) const KEY_PAGEUP: u16 = 104;
pub(crate) const KEY_LEFT: u16 = 105;
pub(crate) const KEY_RIGHT: u16 = 106;
pub(crate) const KEY_END: u16 = 107;
pub(crate) const KEY_DOWN: u16 = 108;
pub(crate) const KEY_PAGEDOWN: u16 = 109;
pub(crate) const KEY_INSERT: u16 = 110;
pub(crate) const KEY_DELETE: u16 = 111;
pub(crate) const KEY_LEFTMETA: u16 = 125;

pub(crate) const MOD_SHIFT: u8 = 1 << 0;
pub(crate) const MOD_CTRL: u8 = 1 << 1;
pub(crate) const MOD_ALT: u8 = 1 << 2;
pub(crate) const MOD_META: u8 = 1 << 3;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum KeyKind {
    Normal(u16),
    StickyModifier { code: u16, mask: u8 },
    CapsLock,
    Hide,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct KeySpec {
    pub rect: Rect,
    pub label: &'static str,
    pub shifted_label: &'static str,
    pub is_letter: bool,
    pub kind: KeyKind,
}

/// Snapshot of keyboard visual highlights passed to the background painter.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct KeyboardVisualState {
    pub hovered: [Option<usize>; 2],
    pub pressed: [Option<usize>; 2],
    pub modifiers: u8,
    pub caps_lock: bool,
}

/// Visual state of the collapsed keyboard bubble passed to the background painter.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct KeyboardBubbleVisualState {
    pub hovered: bool,
}

/// Outcome of one XR frame of one hand's interaction with the virtual keyboard.
#[derive(Debug, Default)]
pub(crate) struct KeyboardFrameOutput {
    pub hand: usize,
    pub events: Vec<(u16, bool)>,
    pub hide_requested: bool,
    pub key_pressed_haptic: bool,
}

#[derive(Clone, Copy)]
struct RowEntry {
    width_units: f32,
    label: &'static str,
    shifted: &'static str,
    is_letter: bool,
    kind: Option<KeyKind>,
}

const fn gap(units: f32) -> RowEntry {
    RowEntry {
        width_units: units,
        label: "",
        shifted: "",
        is_letter: false,
        kind: None,
    }
}

const fn key(width_units: f32, label: &'static str, shifted: &'static str, code: u16) -> RowEntry {
    RowEntry {
        width_units,
        label,
        shifted,
        is_letter: false,
        kind: Some(KeyKind::Normal(code)),
    }
}

const fn letter(label: &'static str, shifted: &'static str, code: u16) -> RowEntry {
    RowEntry {
        width_units: 1.0,
        label,
        shifted,
        is_letter: true,
        kind: Some(KeyKind::Normal(code)),
    }
}

const fn modifier(width_units: f32, label: &'static str, code: u16, mask: u8) -> RowEntry {
    RowEntry {
        width_units,
        label,
        shifted: label,
        is_letter: false,
        kind: Some(KeyKind::StickyModifier { code, mask }),
    }
}

/// Builds the 6-row full US QWERTY + F1–F12 + navigation layout in pixel space.
pub(crate) fn build_layout() -> Vec<KeySpec> {
    let rows: [&[RowEntry]; 6] = [
        // Row 0: Function keys + PrtSc / Ins / Del / Hide (total 18.5u)
        &[
            key(1.15, "Esc", "Esc", KEY_ESC),
            gap(0.35),
            key(1.0, "F1", "F1", KEY_F1),
            key(1.0, "F2", "F2", KEY_F2),
            key(1.0, "F3", "F3", KEY_F3),
            key(1.0, "F4", "F4", KEY_F4),
            gap(0.25),
            key(1.0, "F5", "F5", KEY_F5),
            key(1.0, "F6", "F6", KEY_F6),
            key(1.0, "F7", "F7", KEY_F7),
            key(1.0, "F8", "F8", KEY_F8),
            gap(0.25),
            key(1.0, "F9", "F9", KEY_F9),
            key(1.0, "F10", "F10", KEY_F10),
            key(1.0, "F11", "F11", KEY_F11),
            key(1.0, "F12", "F12", KEY_F12),
            gap(0.5),
            key(1.0, "Prt", "Prt", KEY_SYSRQ),
            key(1.0, "Ins", "Ins", KEY_INSERT),
            RowEntry {
                width_units: 1.0,
                label: "Hide",
                shifted: "Hide",
                is_letter: false,
                kind: Some(KeyKind::Hide),
            },
        ],
        // Row 1: Number row + Home / PgUp / Del (total 18.5u)
        &[
            key(1.0, "`", "~", KEY_GRAVE),
            key(1.0, "1", "!", KEY_1),
            key(1.0, "2", "@", KEY_2),
            key(1.0, "3", "#", KEY_3),
            key(1.0, "4", "$", KEY_4),
            key(1.0, "5", "%", KEY_5),
            key(1.0, "6", "^", KEY_6),
            key(1.0, "7", "&", KEY_7),
            key(1.0, "8", "*", KEY_8),
            key(1.0, "9", "(", KEY_9),
            key(1.0, "0", ")", KEY_0),
            key(1.0, "-", "_", KEY_MINUS),
            key(1.0, "=", "+", KEY_EQUAL),
            key(2.0, "Bksp", "Bksp", KEY_BACKSPACE),
            gap(0.5),
            key(1.0, "Del", "Del", KEY_DELETE),
            key(1.0, "Home", "Home", KEY_HOME),
            key(1.0, "PgUp", "PgUp", KEY_PAGEUP),
        ],
        // Row 2: QWERTY + End / PgDn (total 18.5u)
        &[
            key(1.5, "Tab", "Tab", KEY_TAB),
            letter("q", "Q", KEY_Q),
            letter("w", "W", KEY_W),
            letter("e", "E", KEY_E),
            letter("r", "R", KEY_R),
            letter("t", "T", KEY_T),
            letter("y", "Y", KEY_Y),
            letter("u", "U", KEY_U),
            letter("i", "I", KEY_I),
            letter("o", "O", KEY_O),
            letter("p", "P", KEY_P),
            key(1.0, "[", "{", KEY_LEFTBRACE),
            key(1.0, "]", "}", KEY_RIGHTBRACE),
            key(1.5, "\\", "|", KEY_BACKSLASH),
            gap(0.5),
            gap(1.0),
            key(1.0, "End", "End", KEY_END),
            key(1.0, "PgDn", "PgDn", KEY_PAGEDOWN),
        ],
        // Row 3: Home row (total 15.0u main block)
        &[
            RowEntry {
                width_units: 1.75,
                label: "Caps",
                shifted: "Caps",
                is_letter: false,
                kind: Some(KeyKind::CapsLock),
            },
            letter("a", "A", KEY_A),
            letter("s", "S", KEY_S),
            letter("d", "D", KEY_D),
            letter("f", "F", KEY_F),
            letter("g", "G", KEY_G),
            letter("h", "H", KEY_H),
            letter("j", "J", KEY_J),
            letter("k", "K", KEY_K),
            letter("l", "L", KEY_L),
            key(1.0, ";", ":", KEY_SEMICOLON),
            key(1.0, "'", "\"", KEY_APOSTROPHE),
            key(2.25, "Enter", "Enter", KEY_ENTER),
        ],
        // Row 4: Shift row + Up arrow (total 18.5u)
        &[
            modifier(2.25, "Shift", KEY_LEFTSHIFT, MOD_SHIFT),
            letter("z", "Z", KEY_Z),
            letter("x", "X", KEY_X),
            letter("c", "C", KEY_C),
            letter("v", "V", KEY_V),
            letter("b", "B", KEY_B),
            letter("n", "N", KEY_N),
            letter("m", "M", KEY_M),
            key(1.0, ",", "<", KEY_COMMA),
            key(1.0, ".", ">", KEY_DOT),
            key(1.0, "/", "?", KEY_SLASH),
            modifier(2.75, "Shift", KEY_RIGHTSHIFT, MOD_SHIFT),
            gap(0.5),
            gap(1.0),
            key(1.0, "^", "^", KEY_UP),
            gap(1.0),
        ],
        // Row 5: Modifiers + Space + Arrows (total 18.5u)
        &[
            modifier(1.25, "Ctrl", KEY_LEFTCTRL, MOD_CTRL),
            modifier(1.25, "Win", KEY_LEFTMETA, MOD_META),
            modifier(1.25, "Alt", KEY_LEFTALT, MOD_ALT),
            key(6.25, "Space", "Space", KEY_SPACE),
            modifier(1.25, "Alt", KEY_RIGHTALT, MOD_ALT),
            modifier(1.25, "Ctrl", KEY_RIGHTCTRL, MOD_CTRL),
            gap(2.5),
            gap(0.5),
            key(1.0, "<", "<", KEY_LEFT),
            key(1.0, "v", "v", KEY_DOWN),
            key(1.0, ">", ">", KEY_RIGHT),
        ],
    ];

    let pad_x = 18.0_f32;
    let pad_y = 16.0_f32;
    let key_gap = 7.0_f32;
    let total_units = 18.5_f32;
    let inner_w = KEYBOARD_WIDTH as f32 - pad_x * 2.0;
    let inner_h = KEYBOARD_HEIGHT as f32 - pad_y * 2.0;
    let unit_w = inner_w / total_units;
    let row_h = (inner_h - key_gap * 5.0) / 6.0;

    let mut specs = Vec::with_capacity(90);
    for (row_idx, row) in rows.iter().enumerate() {
        let y = pad_y + row_idx as f32 * (row_h + key_gap);
        let mut x = pad_x;
        for entry in *row {
            let span = entry.width_units * unit_w;
            if let Some(kind) = entry.kind {
                let rect = Rect::new(
                    (x + key_gap * 0.5).round(),
                    y.round(),
                    (span - key_gap).max(8.0).round(),
                    row_h.round(),
                );
                specs.push(KeySpec {
                    rect,
                    label: entry.label,
                    shifted_label: entry.shifted,
                    is_letter: entry.is_letter,
                    kind,
                });
            }
            x += span;
        }
    }
    specs
}

#[derive(Clone, Copy, Debug, Default)]
struct HandKeys {
    hovered: Option<usize>,
    /// Key currently held down by this hand's trigger: `(layout_index, evdev_code)`.
    held: Option<(usize, u16)>,
    /// Trigger state from previous frame for rising/falling edge detection.
    prev_trigger: bool,
}

/// Stack-allocated reference counter for held evdev keycodes (at most 2 hands
/// can hold keys simultaneously, so 4 slots never overflow and avoid heap work).
#[derive(Clone, Copy, Debug, Default)]
struct HeldCounts {
    entries: [(u16, u8); 4],
    len: usize,
}

impl HeldCounts {
    /// Increments the hold count for `code`. Returns `true` when it transitions
    /// `0 -> 1` (caller must emit key `down`).
    fn increment(&mut self, code: u16) -> bool {
        for (existing, count) in &mut self.entries[..self.len] {
            if *existing == code {
                *count = count.saturating_add(1);
                return false;
            }
        }
        debug_assert!(self.len < self.entries.len());
        if self.len < self.entries.len() {
            self.entries[self.len] = (code, 1);
            self.len += 1;
        }
        true
    }

    /// Decrements the hold count for `code`. Returns `true` when it transitions
    /// `1 -> 0` (caller must emit key `up`).
    fn decrement(&mut self, code: u16) -> bool {
        for idx in 0..self.len {
            if self.entries[idx].0 == code {
                if self.entries[idx].1 > 1 {
                    self.entries[idx].1 -= 1;
                    return false;
                }
                self.len -= 1;
                self.entries[idx] = self.entries[self.len];
                return true;
            }
        }
        false
    }

    fn clear(&mut self) {
        self.len = 0;
    }
}

/// Interactive state machine for the virtual keyboard on the XR thread.
pub(crate) struct KeyboardState {
    layout: Vec<KeySpec>,
    hands: [HandKeys; 2],
    held_count: HeldCounts,
    /// Active sticky modifiers and the exact evdev keycode pressed for each slot:
    /// `[Shift, Ctrl, Alt, Meta]`.
    latched_mod_codes: [Option<u16>; 4],
    caps_lock: bool,
}

impl Default for KeyboardState {
    fn default() -> Self {
        Self::new()
    }
}

impl KeyboardState {
    pub(crate) fn new() -> Self {
        Self {
            layout: build_layout(),
            hands: [HandKeys::default(); 2],
            held_count: HeldCounts::default(),
            latched_mod_codes: [None; 4],
            caps_lock: false,
        }
    }

    pub(crate) fn visual_state(&self) -> KeyboardVisualState {
        let mut modifiers = 0_u8;
        for (slot, code) in self.latched_mod_codes.iter().enumerate() {
            if code.is_some() {
                modifiers |= 1 << slot;
            }
        }
        KeyboardVisualState {
            hovered: [self.hands[0].hovered, self.hands[1].hovered],
            pressed: [
                self.hands[0].held.map(|(idx, _)| idx),
                self.hands[1].held.map(|(idx, _)| idx),
            ],
            modifiers,
            caps_lock: self.caps_lock,
        }
    }

    pub(crate) fn hit_test(&self, pixel: [f32; 2]) -> Option<usize> {
        let pt = Point::new(pixel[0], pixel[1]);
        self.layout.iter().position(|k| k.rect.contains(pt))
    }

    fn any_normal_key_held(&self) -> bool {
        self.hands.iter().any(|h| {
            h.held
                .is_some_and(|(idx, _)| matches!(self.layout[idx].kind, KeyKind::Normal(_)))
        })
    }

    fn release_held_for_hand(&mut self, hand: usize, events: &mut Vec<(u16, bool)>) {
        if let Some((idx, code)) = self.hands[hand].held.take() {
            if self.held_count.decrement(code) {
                events.push((code, false));
            }
            // Auto-unlatch sticky modifiers once no normal key remains held by
            // either hand.
            if matches!(self.layout[idx].kind, KeyKind::Normal(_)) && !self.any_normal_key_held() {
                for slot in &mut self.latched_mod_codes {
                    if let Some(mod_code) = slot.take() {
                        events.push((mod_code, false));
                    }
                }
            }
        }
    }

    /// Updates hover and trigger press/release state for one hand on one frame.
    ///
    /// When `pixel` is `None`, hover clears and any key held by `hand` is
    /// released, while `prev_trigger` still tracks `trigger` so drifting back
    /// onto the keyboard with the trigger already held never fires a spurious
    /// keypress.
    pub(crate) fn update(
        &mut self,
        hand: usize,
        pixel: Option<[f32; 2]>,
        trigger: bool,
    ) -> KeyboardFrameOutput {
        let mut out = KeyboardFrameOutput {
            hand,
            ..KeyboardFrameOutput::default()
        };
        if hand >= self.hands.len() {
            return out;
        }
        let hovered = pixel.and_then(|p| self.hit_test(p));
        self.hands[hand].hovered = hovered;

        let rising = trigger && !self.hands[hand].prev_trigger;
        let falling = !trigger && self.hands[hand].prev_trigger;
        self.hands[hand].prev_trigger = trigger;

        if pixel.is_none() {
            self.release_held_for_hand(hand, &mut out.events);
            return out;
        }

        if rising {
            if let Some(idx) = hovered {
                match self.layout[idx].kind {
                    KeyKind::Normal(code) => {
                        self.release_held_for_hand(hand, &mut out.events);
                        if self.held_count.increment(code) {
                            out.events.push((code, true));
                        }
                        self.hands[hand].held = Some((idx, code));
                        out.key_pressed_haptic = true;
                    }
                    KeyKind::StickyModifier { code, mask } => {
                        let slot = mask.trailing_zeros() as usize;
                        if let Some(prev_code) = self.latched_mod_codes[slot].take() {
                            out.events.push((prev_code, false));
                        } else {
                            self.latched_mod_codes[slot] = Some(code);
                            out.events.push((code, true));
                        }
                        out.key_pressed_haptic = true;
                    }
                    KeyKind::CapsLock => {
                        self.release_held_for_hand(hand, &mut out.events);
                        if self.held_count.increment(KEY_CAPSLOCK) {
                            out.events.push((KEY_CAPSLOCK, true));
                            self.caps_lock = !self.caps_lock;
                        }
                        self.hands[hand].held = Some((idx, KEY_CAPSLOCK));
                        out.key_pressed_haptic = true;
                    }
                    KeyKind::Hide => {
                        out.hide_requested = true;
                        out.key_pressed_haptic = true;
                    }
                }
            }
        } else if falling {
            self.release_held_for_hand(hand, &mut out.events);
        }

        out
    }

    /// Releases any key held by `hand` (applying the shared sticky-modifier
    /// unlatch rule) and clears its hover and trigger state.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn release_hand(&mut self, hand: usize) -> Vec<(u16, bool)> {
        let mut events = Vec::new();
        if hand >= self.hands.len() {
            return events;
        }
        self.release_held_for_hand(hand, &mut events);
        self.hands[hand].hovered = None;
        self.hands[hand].prev_trigger = false;
        events
    }

    /// Releases any currently held keys across both hands and all latched
    /// sticky modifiers, emitting at most one `up` per keycode.
    pub(crate) fn release_all(&mut self) -> Vec<(u16, bool)> {
        let mut events = Vec::new();
        for hand in 0..self.hands.len() {
            if let Some((_, code)) = self.hands[hand].held.take() {
                if self.held_count.decrement(code) {
                    events.push((code, false));
                }
            }
            self.hands[hand].hovered = None;
            self.hands[hand].prev_trigger = false;
        }
        self.held_count.clear();
        for slot in &mut self.latched_mod_codes {
            if let Some(mod_code) = slot.take() {
                events.push((mod_code, false));
            }
        }
        events
    }
}

/// Renders the virtual keyboard canvas on the menu background thread.
pub(crate) struct KeyboardPainter {
    canvas: Canvas,
    fonts: Fonts,
    theme: Theme,
    layout: Vec<KeySpec>,
}

impl KeyboardPainter {
    pub(crate) fn new(appearance: Appearance) -> Result<Self, snail_ui::FontError> {
        Ok(Self {
            canvas: Canvas::new(KEYBOARD_WIDTH, KEYBOARD_HEIGHT),
            fonts: Fonts::with_set(appearance.font_category().set())?,
            theme: appearance.theme(),
            layout: build_layout(),
        })
    }

    pub(crate) fn paint(&mut self, state: KeyboardVisualState) -> &Canvas {
        self.canvas.clear(Color::TRANSPARENT);
        let bounds = self.canvas.bounds();
        self.canvas
            .fill_rounded_rect(bounds, 22.0, self.theme.background);
        self.canvas
            .stroke_rounded_rect(bounds.inset(1.0), 21.0, 2.0, self.theme.border);

        let shift_active = state.modifiers & MOD_SHIFT != 0;
        let letters_upper = shift_active ^ state.caps_lock;

        for (idx, spec) in self.layout.iter().enumerate() {
            let is_pressed = state.pressed.contains(&Some(idx));
            let is_hovered = state.hovered.contains(&Some(idx));
            let is_latched = match spec.kind {
                KeyKind::StickyModifier { mask, .. } => state.modifiers & mask != 0,
                KeyKind::CapsLock => state.caps_lock,
                _ => false,
            };
            let is_hide = matches!(spec.kind, KeyKind::Hide);

            let (fill, border, text_color) = if is_pressed {
                (
                    self.theme.accent,
                    self.theme.accent_hover,
                    self.theme.on_accent,
                )
            } else if is_latched {
                (
                    self.theme.accent.with_alpha(90),
                    self.theme.accent,
                    self.theme.text,
                )
            } else if is_hide {
                let bg = if is_hovered {
                    self.theme.danger.with_alpha(200)
                } else {
                    self.theme.danger.with_alpha(120)
                };
                (bg, self.theme.danger, self.theme.text)
            } else if is_hovered {
                (self.theme.surface_hover, self.theme.accent, self.theme.text)
            } else {
                (self.theme.surface, self.theme.border, self.theme.text)
            };

            self.canvas.fill_rounded_rect(spec.rect, 10.0, fill);
            self.canvas
                .stroke_rounded_rect(spec.rect, 10.0, 1.5, border);

            let label = if spec.is_letter {
                if letters_upper {
                    spec.shifted_label
                } else {
                    spec.label
                }
            } else if shift_active {
                spec.shifted_label
            } else {
                spec.label
            };

            let font_size = if label.len() <= 1 {
                26.0
            } else if label.len() <= 3 {
                20.0
            } else {
                18.0
            };
            let weight = if is_pressed || is_latched || label.len() == 1 {
                Weight::Bold
            } else {
                Weight::Medium
            };
            let style = TextStyle::new(font_size, weight, text_color);
            self.fonts
                .draw_in(&mut self.canvas, style, spec.rect, Align::Center, label);
        }

        &self.canvas
    }
}

/// Renders the collapsed keyboard bubble (liquid drop + [`Icon::Keyboard`] +
/// optional hover accent ring) on the menu background thread.
pub(crate) struct KeyboardBubblePainter {
    canvas: Canvas,
    appearance: Appearance,
}

impl KeyboardBubblePainter {
    pub(crate) fn new(appearance: Appearance) -> Self {
        Self {
            canvas: Canvas::new(KEYBOARD_BUBBLE_SIZE, KEYBOARD_BUBBLE_SIZE),
            appearance,
        }
    }

    pub(crate) fn set_appearance(&mut self, appearance: Appearance) {
        self.appearance = appearance;
    }

    pub(crate) fn paint(&mut self, state: KeyboardBubbleVisualState) -> &Canvas {
        self.canvas.clear(Color::TRANSPARENT);
        let size = KEYBOARD_BUBBLE_SIZE as f32;
        let center = Point::new(size * 0.5, size * 0.5);
        let mut field = GooField::new(0.0);
        field.push(GooShape::circle(center, 78.0));
        self.canvas.goo(&field, &self.appearance.liquid());
        if state.hovered {
            self.canvas.stroke_arc(
                center,
                85.0,
                5.0,
                0.0,
                1.0,
                self.appearance.theme().accent,
            );
        }
        draw_icon(
            &mut self.canvas,
            Icon::Keyboard,
            center,
            86.0,
            self.appearance.on_liquid(),
        );
        &self.canvas
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layout_keys_fit_canvas_never_overlap_and_are_all_allowed() {
        let layout = build_layout();
        assert!(layout.len() >= 75, "expected full US QWERTY + F-keys + nav");
        let canvas = Rect::new(0.0, 0.0, KEYBOARD_WIDTH as f32, KEYBOARD_HEIGHT as f32);
        for (i, a) in layout.iter().enumerate() {
            assert!(
                a.rect.x >= canvas.x && a.rect.right() <= canvas.right(),
                "{a:?}"
            );
            assert!(
                a.rect.y >= canvas.y && a.rect.bottom() <= canvas.bottom(),
                "{a:?}"
            );
            assert!(a.rect.w > 0.0 && a.rect.h > 0.0);
            match a.kind {
                KeyKind::Normal(code) | KeyKind::StickyModifier { code, .. } => {
                    assert!(
                        snail_protocol::keyboard_v1_key_allowed(code),
                        "key {} ({code}) must be allowed by KEYBOARD_V1",
                        a.label
                    );
                }
                KeyKind::CapsLock => {
                    assert!(snail_protocol::keyboard_v1_key_allowed(KEY_CAPSLOCK));
                }
                KeyKind::Hide => {}
            }
            for b in &layout[i + 1..] {
                assert!(
                    a.rect.intersect(b.rect).is_empty(),
                    "keys {} and {} overlap",
                    a.label,
                    b.label
                );
            }
        }
    }

    fn key_center(kb: &KeyboardState, pred: impl Fn(&KeySpec) -> bool) -> [f32; 2] {
        let c = kb.layout.iter().find(|k| pred(k)).unwrap().rect.center();
        [c.x, c.y]
    }

    #[test]
    fn sticky_shift_latches_and_auto_releases_after_letter() {
        let mut kb = KeyboardState::new();
        let shift_pt = key_center(&kb, |k| {
            matches!(
                k.kind,
                KeyKind::StickyModifier {
                    code: KEY_LEFTSHIFT,
                    ..
                }
            )
        });
        let a_pt = key_center(&kb, |k| matches!(k.kind, KeyKind::Normal(KEY_A)));

        // Click Shift with right hand (1): latches and sends KEY_LEFTSHIFT down.
        let down = kb.update(1, Some(shift_pt), true);
        assert_eq!(down.hand, 1);
        assert_eq!(down.events, vec![(KEY_LEFTSHIFT, true)]);
        assert!(down.key_pressed_haptic);
        assert_eq!(kb.visual_state().modifiers, MOD_SHIFT);
        let up = kb.update(1, Some(shift_pt), false);
        assert!(up.events.is_empty());
        assert_eq!(kb.visual_state().modifiers, MOD_SHIFT);

        // Press and release A with left hand (0): shared Shift applies and unlatches on release.
        let a_down = kb.update(0, Some(a_pt), true);
        assert_eq!(a_down.hand, 0);
        assert_eq!(a_down.events, vec![(KEY_A, true)]);
        let a_up = kb.update(0, Some(a_pt), false);
        assert_eq!(a_up.events, vec![(KEY_A, false), (KEY_LEFTSHIFT, false)]);
        assert_eq!(kb.visual_state().modifiers, 0);
    }

    #[test]
    fn hide_key_requests_hide_and_release_all_clears_held_keys() {
        let mut kb = KeyboardState::new();
        let ctrl_pt = key_center(&kb, |k| {
            matches!(
                k.kind,
                KeyKind::StickyModifier {
                    code: KEY_LEFTCTRL,
                    ..
                }
            )
        });
        let a_pt = key_center(&kb, |k| matches!(k.kind, KeyKind::Normal(KEY_A)));
        let b_pt = key_center(&kb, |k| matches!(k.kind, KeyKind::Normal(KEY_B)));
        let hide_pt = key_center(&kb, |k| matches!(k.kind, KeyKind::Hide));

        kb.update(1, Some(ctrl_pt), true);
        kb.update(1, Some(ctrl_pt), false);
        kb.update(0, Some(a_pt), true);
        kb.update(1, Some(b_pt), true);
        let released = kb.release_all();
        assert_eq!(
            released,
            vec![(KEY_A, false), (KEY_B, false), (KEY_LEFTCTRL, false)]
        );
        assert_eq!(kb.visual_state().modifiers, 0);
        assert_eq!(kb.visual_state().pressed, [None, None]);

        let hide = kb.update(1, Some(hide_pt), true);
        assert!(hide.hide_requested);
        assert!(hide.events.is_empty());
    }

    #[test]
    fn two_hands_type_overlapping_keys_dedup_same_key_and_share_sticky_modifiers() {
        let mut kb = KeyboardState::new();
        let a_pt = key_center(&kb, |k| matches!(k.kind, KeyKind::Normal(KEY_A)));
        let b_pt = key_center(&kb, |k| matches!(k.kind, KeyKind::Normal(KEY_B)));
        let shift_pt = key_center(&kb, |k| {
            matches!(
                k.kind,
                KeyKind::StickyModifier {
                    code: KEY_LEFTSHIFT,
                    ..
                }
            )
        });

        // 1. Overlapping A (left) and B (right) with latched Shift:
        //    Shift stays latched until the LAST normal key is released.
        assert_eq!(
            kb.update(0, Some(shift_pt), true).events,
            vec![(KEY_LEFTSHIFT, true)]
        );
        kb.update(0, Some(shift_pt), false);

        assert_eq!(kb.update(0, Some(a_pt), true).events, vec![(KEY_A, true)]);
        assert_eq!(kb.update(1, Some(b_pt), true).events, vec![(KEY_B, true)]);
        assert_eq!(kb.visual_state().modifiers, MOD_SHIFT);

        // Release A while B is still held -> A up only, Shift stays latched!
        assert_eq!(kb.update(0, Some(a_pt), false).events, vec![(KEY_A, false)]);
        assert_eq!(kb.visual_state().modifiers, MOD_SHIFT);

        // Release B -> B up AND Shift up!
        assert_eq!(
            kb.update(1, Some(b_pt), false).events,
            vec![(KEY_B, false), (KEY_LEFTSHIFT, false)]
        );
        assert_eq!(kb.visual_state().modifiers, 0);

        // 2. Both hands pressing the SAME key emits only one down and one up.
        let left_down = kb.update(0, Some(a_pt), true);
        assert_eq!(left_down.events, vec![(KEY_A, true)]);
        assert!(left_down.key_pressed_haptic);
        let right_down = kb.update(1, Some(a_pt), true);
        assert!(right_down.events.is_empty(), "no duplicate key down");
        assert!(right_down.key_pressed_haptic);

        // First hand releases -> no up yet.
        assert!(kb.update(0, Some(a_pt), false).events.is_empty());
        // Second hand releases -> single up emitted.
        assert_eq!(kb.update(1, Some(a_pt), false).events, vec![(KEY_A, false)]);

        // 3. Same key held by both hands + release_all emits a single up.
        kb.update(0, Some(a_pt), true);
        kb.update(1, Some(a_pt), true);
        assert_eq!(kb.release_all(), vec![(KEY_A, false)]);
    }

    #[test]
    fn leaving_keyboard_releases_only_that_hand_and_prevents_reentry_press() {
        let mut kb = KeyboardState::new();
        let a_pt = key_center(&kb, |k| matches!(k.kind, KeyKind::Normal(KEY_A)));
        let b_pt = key_center(&kb, |k| matches!(k.kind, KeyKind::Normal(KEY_B)));

        assert_eq!(kb.update(0, Some(a_pt), true).events, vec![(KEY_A, true)]);
        assert_eq!(kb.update(1, Some(b_pt), true).events, vec![(KEY_B, true)]);

        // Left leaves keyboard while trigger stays held -> releases A only.
        assert_eq!(kb.update(0, None, true).events, vec![(KEY_A, false)]);
        assert!(kb.visual_state().pressed[0].is_none());
        assert!(kb.visual_state().pressed[1].is_some());

        // Left drifts back onto keyboard with trigger STILL held -> no spurious press.
        assert!(kb.update(0, Some(a_pt), true).events.is_empty());

        // Explicit release_hand on right releases B.
        assert_eq!(kb.release_hand(1), vec![(KEY_B, false)]);
    }

    #[test]
    fn caps_lock_double_press_does_not_desync_visual_state() {
        let mut kb = KeyboardState::new();
        let caps_pt = key_center(&kb, |k| matches!(k.kind, KeyKind::CapsLock));
        let first = kb.update(0, Some(caps_pt), true);
        assert_eq!(first.events, vec![(KEY_CAPSLOCK, true)]);
        assert!(kb.visual_state().caps_lock);
        // Second hand pressing CapsLock while first still holds it sends no OS
        // down event, so visual caps_lock must stay true.
        let second = kb.update(1, Some(caps_pt), true);
        assert!(second.events.is_empty());
        assert!(kb.visual_state().caps_lock);
        assert!(kb.update(0, Some(caps_pt), false).events.is_empty());
        assert_eq!(
            kb.update(1, Some(caps_pt), false).events,
            vec![(KEY_CAPSLOCK, false)]
        );
    }

    #[test]
    fn painter_renders_distinct_idle_hovered_and_bubble_frames() {
        let mut painter = KeyboardPainter::new(Appearance::Nacar).unwrap();
        let idle = snail_ui::canvas_hash(painter.paint(KeyboardVisualState::default()));
        let shifted = snail_ui::canvas_hash(painter.paint(KeyboardVisualState {
            hovered: [Some(0), Some(5)],
            modifiers: MOD_SHIFT,
            ..KeyboardVisualState::default()
        }));
        assert_ne!(idle, shifted);

        // Bubble renders distinctly across all 4 appearances and hover states.
        let mut idle_hashes = Vec::new();
        for appearance in Appearance::ALL {
            let mut bp = KeyboardBubblePainter::new(appearance);
            let h_idle = snail_ui::canvas_hash(bp.paint(KeyboardBubbleVisualState { hovered: false }));
            let h_hover = snail_ui::canvas_hash(bp.paint(KeyboardBubbleVisualState { hovered: true }));
            assert_ne!(h_idle, h_hover, "{appearance:?} hover must repaint");
            // Corners stay transparent so the liquid drop floats cleanly.
            assert_eq!(bp.paint(KeyboardBubbleVisualState::default()).pixel(0, 0), [0; 4]);
            idle_hashes.push(h_idle);
        }
        for i in 0..idle_hashes.len() {
            for j in (i + 1)..idle_hashes.len() {
                assert_ne!(idle_hashes[i], idle_hashes[j]);
            }
        }
    }
}
