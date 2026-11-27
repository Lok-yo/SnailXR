//! v0.7 desktop content, capture sources and pointer values (RFC-0006).

/// What a stream generation shows. Carried by `StreamStart` from v0.7.
///
/// Sessions negotiated below v0.7 can only express [`Self::Immersive`].
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum StreamContent {
    /// Stereo frames rendered by a VR application.
    Immersive,
    /// Mono frames of a desktop source (`DESKTOP_V1`).
    Desktop {
        /// Nonzero [`Source::id`] being shown.
        source_id: u32,
    },
}

/// Kind of a desktop capture source.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
#[repr(u8)]
pub enum SourceKind {
    /// A whole monitor.
    Monitor = 0,
    /// One application window.
    Window = 1,
}

impl SourceKind {
    pub(crate) const fn from_wire(value: u8) -> Option<Self> {
        match value {
            0 => Some(Self::Monitor),
            1 => Some(Self::Window),
            _ => None,
        }
    }
}

/// One desktop source listed in a `SourceList`.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct Source<'a> {
    /// Nonzero ID. Window IDs are only valid during the current session.
    pub id: u32,
    /// Monitor or window.
    pub kind: SourceKind,
    /// Width in pixels (nonzero).
    pub width: u32,
    /// Height in pixels (nonzero).
    pub height: u32,
    /// Refresh rate in millihertz, or `0` when unknown.
    pub refresh_millihz: u32,
    /// UTF-8 display name, `1..=`[`crate::MAX_SOURCE_NAME_BYTES`] bytes.
    pub name: &'a str,
}

/// Pointer button carried by `PointerButton`.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
#[repr(u8)]
pub enum PointerButtonId {
    /// Primary button.
    Left = 0,
    /// Secondary button.
    Right = 1,
    /// Middle button or wheel click.
    Middle = 2,
}

impl PointerButtonId {
    pub(crate) const fn from_wire(value: u8) -> Option<Self> {
        match value {
            0 => Some(Self::Left),
            1 => Some(Self::Right),
            2 => Some(Self::Middle),
            _ => None,
        }
    }
}

/// Whether a `KEYBOARD_V1` server injects Linux evdev key `code` (RFC-0009).
///
/// Covers a full US QWERTY keyboard: letters, digits, punctuation, F1–F12,
/// modifiers, navigation and editing keys. Power, sleep, media, keypad and
/// vendor keys are never injected, whatever a headset sends.
pub const fn keyboard_v1_key_allowed(code: u16) -> bool {
    matches!(
        code,
        // ESC, digits, punctuation, letters, BACKSPACE, TAB, ENTER, LEFTCTRL,
        // LEFTSHIFT, RIGHTSHIFT (KEY_KPASTERISK = 55 excluded).
        1..=54
        // LEFTALT, SPACE, CAPSLOCK, F1..F10.
        | 56..=68
        // F11, F12.
        | 87 | 88
        // RIGHTCTRL, SYSRQ (Print Screen), RIGHTALT.
        | 97 | 99 | 100
        // HOME, UP, PAGEUP, LEFT, RIGHT, END, DOWN, PAGEDOWN, INSERT, DELETE.
        | 102..=111
        // LEFTMETA, RIGHTMETA.
        | 125 | 126
    )
}

#[cfg(test)]
mod keyboard_tests {
    use super::keyboard_v1_key_allowed;

    #[test]
    fn keyboard_allow_list_has_typing_keys_but_no_system_keys() {
        // KEY_A, KEY_ENTER, KEY_LEFTSHIFT, KEY_F12, KEY_DELETE, KEY_LEFTMETA.
        for key in [30, 28, 42, 88, 111, 125] {
            assert!(keyboard_v1_key_allowed(key), "{key}");
        }
        // 0, KEY_KPASTERISK, KEY_NUMLOCK, KEY_MUTE, KEY_POWER, KEY_SLEEP, KEY_MAX.
        for key in [0, 55, 69, 113, 116, 142, 0x2ff] {
            assert!(!keyboard_v1_key_allowed(key), "{key}");
        }
    }
}
