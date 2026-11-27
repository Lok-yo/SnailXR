# RFC-0009: Virtual Keyboard (`KEYBOARD_V1`)

- **Status**: Implemented
- **Protocol**: `v0.11` (`CapabilityFlags::KEYBOARD_V1 = 1 << 14`, `MessageType::KeyEvent = 34`)
- **Depends on**: RFC-0006 (`DESKTOP_V1`, `POINTER_V1`), `DESKTOP_OVERLAY_V1`, `DESKTOP_LAYER_V1`

## 1. Goal

Provide an ergonomic, full US QWERTY virtual keyboard anchored directly beneath
the virtual desktop screen in **both** desktop contexts:

1. **Standalone desktop mode** — anchored below the OpenXR desktop composition
   layer (both flat quad and curved cylinder shapes).
2. **In-VR desktop overlay inside VRChat** (`DESKTOP_OVERLAY_V1` / `DESKTOP_LAYER_V1`) —
   anchored below the in-VR desktop quad in headset `LOCAL` space, moving,
   rotating, and scaling rigidly with the screen as the user grabs, resizes, or
   recenters either the screen or the keyboard.

## 2. Wire Contract

`KeyEvent` (`MessageType = 34`, `KEY_EVENT_LEN = 7`) travels **exclusively on
the reliable TCP control stream** so key press and release edges are never lost
or reordered:

| Offset | Size | Field | Rule |
| ---: | ---: | --- | --- |
| 0 | 4 | `sequence: u32` | Monotonic per session |
| 4 | 2 | `key: u16` | Linux evdev `KEY_*` code in `1..=0x2ff` (`MAX_KEY_CODE`) |
| 6 | 1 | `pressed: u8` | `0` release, `1` press |

### Capability & Version Gating

- Advertised via `CapabilityFlags::KEYBOARD_V1` (`1 << 14`), introduced in
  protocol minor `v0.11` (`KEYBOARD_MINOR`).
- `message_permitted` requires `version >= 0.11` and negotiated `KEYBOARD_V1`.
- Modifiers are ordinary `KeyEvent` edges (e.g. `KEY_LEFTSHIFT` down, `KEY_A`
  down/up, `KEY_LEFTSHIFT` up).

### Security & Safety Allow-List

`snail_protocol::keyboard_v1_key_allowed(code)` defines the exact allow-list of
injectable Linux evdev key codes: full US QWERTY letters, digits, punctuation,
`F1`–`F12`, modifiers (`Shift`, `Ctrl`, `Alt`, `Meta`, `CapsLock`), and
navigation/editing keys (`Esc`, `Tab`, `Enter`, `Backspace`, `Space`, arrows,
`Home`, `End`, `PgUp`, `PgDn`, `Insert`, `Delete`, `SysRq`). System-control
keys (`KEY_POWER`, `KEY_SLEEP`, media/vendor keys) are always ignored.

## 3. Server Injection (`snail-local-ipc` / `snail-server`)

- `snail_local_ipc::VirtualKeyboard` opens `/dev/uinput` lazily on the first
  accepted key press, registering a `SnailXR Virtual Keyboard` device with only
  the allow-listed `EV_KEY` codes.
- If `/dev/uinput` is unavailable or lacks permissions, it logs once and
  degrades cleanly to a no-op.
- Key presses are injected only while `DesktopLink::pointer_active()` is true
  (standalone desktop mode or visible in-VR desktop overlay). Releases are
  always honoured.
- Leaving desktop input, closing the overlay, or ending the session calls
  `VirtualKeyboard::release_all()` so no key or modifier can ever remain stuck.
- Key autorepeat is left to the Linux desktop compositor / X server.

## 4. Headset Rendering & Interaction (`snail-quest`)

- Rendered as OpenXR overlay layer `KEYBOARD` (`1440×480` px, 3:1 aspect ratio)
  and its collapsed bubble `KEYBOARD_BUBBLE` (`192×192` px) on the existing
  `MenuRenderer` background thread so the XR frame thread does zero glyph
  rasterization.
- Anchored directly below the screen bottom edge with a fixed gap (`4 cm`) and
  an upward ergonomic tilt (`18°` around screen local `+X`), scaling
  proportionally to screen width (`0.65 m`–`1.35 m`).
- **Two-handed typing**: both left and right controllers can aim and type on the
  virtual keyboard simultaneously (`BEAM`/`CURSOR` and `BEAM_2`/`CURSOR_2`),
  with per-hand hover/press tracking and reference-counted held keycodes so
  pressing the same key with both hands emits a single `down` and a single `up`.
  The desktop mouse remains single-cursor and is never stolen by a hand aiming
  at the keyboard or bubble.
- Sticky one-shot modifiers (`Shift`, `Ctrl`, `Alt`, `Win`) and `Caps` are
  shared between both hands: modifiers latch on click and auto-release once no
  normal key remains held by either hand.
- **Hide fade & collapsed bubble**: pressing `Hide` (or toggling from the
  **Desktop** tab) releases held keys/modifiers immediately, fades the keyboard
  out over `220 ms` via `XR_KHR_composition_layer_color_scale_bias`
  (`OverlayQuad::opacity`) without repainting the keyboard texture, and pops in
  a floating liquid bubble (`Icon::Keyboard`) below the screen's bottom-left
  corner (following the left edge of the curved cylinder when curved). Tapping
  the bubble reabsorbs it in `120 ms` and restores the keyboard in `260 ms`.
- Inside VRChat (`vr_desktop_open`), aiming at the keyboard or bubble blocks
  only that hand's controller inputs from reaching VRChat (with entry-button
  masking) so typing never fires VRChat triggers or avatar gestures, and
  gripping the screen, keyboard, or bubble drags and resizes the entire
  assembly together.
- Toggling the keyboard from the **Desktop** tab inside VRChat while the in-VR
  desktop screen is closed opens both screen and keyboard immediately together.
