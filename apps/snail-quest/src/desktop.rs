//! Desktop mode on the headset (UX-11): the monitors the PC offers, the one
//! on screen, and the one the user picked in the menu.
//!
//! The network worker fills it from `SourceList` and `StreamStart.content`
//! and sends what the menu asks for as `SourceSelect`. Everything here is
//! plain state behind one short lock, safe to read from the render thread.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard};

use snail_protocol::PointerButtonId;

const MAX_PENDING_POINTER_BUTTONS: usize = 32;
const MAX_PENDING_KEY_EVENTS: usize = 64;

/// One monitor of the PC.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct DesktopMonitor {
    pub id: u32,
    pub name: String,
    pub width: u32,
    pub height: u32,
    pub refresh_millihz: u32,
}

/// What the menu shows.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct DesktopView {
    /// The connected PC can stream its desktop (`DESKTOP_V1`).
    pub available: bool,
    /// The connected PC supports compositing the desktop inside VR (`DESKTOP_OVERLAY_V1`).
    pub overlay_available: bool,
    /// The connected PC supports virtual keyboard events (`KEYBOARD_V1`).
    pub keyboard_available: bool,
    pub monitors: Vec<DesktopMonitor>,
    /// Monitor on screen right now (`None` in immersive mode).
    pub showing: Option<u32>,
    /// Changes whenever anything above changes.
    pub revision: u64,
}

/// In-VR desktop overlay update to send to the PC (`DESKTOP_OVERLAY_V1`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct DesktopOverlayUpdate {
    pub visible: bool,
    pub source_id: u32,
    pub position: [f32; 3],
    pub orientation: [f32; 4],
    pub size: [f32; 2],
}

#[derive(Debug, Default)]
struct State {
    view: DesktopView,
    select: Option<u32>,
    pointer_available: bool,
    overlay_available: bool,
    keyboard_available: bool,
    overlay_visible: bool,
    overlay_source_id: u32,
    session_generation: u64,
    pending_overlay_reliable: Option<DesktopOverlayUpdate>,
    pending_overlay_realtime: Option<DesktopOverlayUpdate>,
    pending_motion: Option<(u32, f32, f32)>,
    pending_buttons: VecDeque<(PointerButtonId, bool)>,
    pending_scroll: [f32; 2],
    pending_keys: VecDeque<(u16, bool)>,
}

/// Shared by the network worker and the menu.
#[derive(Clone, Debug, Default)]
pub(crate) struct DesktopHandle {
    state: Arc<Mutex<State>>,
    layer: crate::desktop_layer::DesktopLayerLink,
}

impl DesktopHandle {
    /// The native desktop layer stream (`DESKTOP_LAYER_V1`).
    pub(crate) fn layer(&self) -> &crate::desktop_layer::DesktopLayerLink {
        &self.layer
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    fn change(&self, apply: impl FnOnce(&mut DesktopView)) {
        let mut state = self.lock();
        let before = state.view.clone();
        apply(&mut state.view);
        if state.view != before {
            state.view.revision = before.revision.wrapping_add(1);
        }
    }

    /// A session started; `available` when it negotiated `DESKTOP_V1`.
    pub(crate) fn begin_session(&self, available: bool) {
        {
            let mut state = self.lock();
            state.select = None;
            state.pointer_available = false;
            state.overlay_available = false;
            state.keyboard_available = false;
            state.overlay_visible = false;
            state.overlay_source_id = 0;
            state.session_generation = state.session_generation.wrapping_add(1);
            state.pending_overlay_reliable = None;
            state.pending_overlay_realtime = None;
            state.pending_motion = None;
            state.pending_buttons.clear();
            state.pending_scroll = [0.0; 2];
            state.pending_keys.clear();
        }
        self.change(|view| {
            view.available = available;
            view.overlay_available = false;
            view.keyboard_available = false;
            view.monitors.clear();
            view.showing = None;
        });
    }

    /// Marks whether the current session negotiated `DESKTOP_OVERLAY_V1`.
    pub(crate) fn set_overlay_available(&self, available: bool) {
        {
            let mut state = self.lock();
            state.overlay_available = available;
            if !available {
                state.overlay_visible = false;
                state.pending_overlay_reliable = None;
                state.pending_overlay_realtime = None;
            }
        }
        self.change(|view| view.overlay_available = available);
    }

    /// True when the connected PC supports the in-VR desktop overlay.
    pub(crate) fn overlay_available(&self) -> bool {
        self.lock().overlay_available
    }

    /// Monotonic counter incremented on every session boundary so the menu
    /// detects fast reconnects between OpenXR frames.
    pub(crate) fn session_generation(&self) -> u64 {
        self.lock().session_generation
    }

    /// Publishes an in-VR desktop overlay update. `reliable` is true for
    /// open/close transitions (sent over TCP) and false for live pose drags
    /// (sent over UDP).
    pub(crate) fn publish_overlay(&self, update: DesktopOverlayUpdate, reliable: bool) {
        let mut state = self.lock();
        if !state.overlay_available {
            return;
        }
        state.overlay_visible = update.visible;
        state.overlay_source_id = update.source_id;
        if reliable {
            state.pending_overlay_reliable = Some(update);
            state.pending_overlay_realtime = None;
        } else {
            state.pending_overlay_realtime = Some(update);
        }
    }

    pub(crate) fn take_overlay_reliable(&self) -> Option<DesktopOverlayUpdate> {
        self.lock().pending_overlay_reliable.take()
    }

    pub(crate) fn take_overlay_realtime(&self) -> Option<DesktopOverlayUpdate> {
        self.lock().pending_overlay_realtime.take()
    }

    /// Marks whether the current session negotiated `POINTER_V1`.
    pub(crate) fn set_pointer_available(&self, available: bool) {
        let mut state = self.lock();
        state.pointer_available = available;
        if !available {
            state.pending_motion = None;
            state.pending_buttons.clear();
            state.pending_scroll = [0.0; 2];
        }
    }

    pub(crate) fn push_pointer_motion(&self, u: f32, v: f32) {
        if !u.is_finite() || !v.is_finite() {
            return;
        }
        let mut state = self.lock();
        if !state.pointer_available {
            return;
        }
        let source_id = state.view.showing.or_else(|| {
            state.overlay_visible.then(|| {
                if state.overlay_source_id != 0 {
                    state.overlay_source_id
                } else {
                    state
                        .view
                        .monitors
                        .first()
                        .map_or(1, |monitor| monitor.id.max(1))
                }
            })
        });
        let Some(source_id) = source_id else {
            return;
        };
        state.pending_motion = Some((source_id, u.clamp(0.0, 1.0), v.clamp(0.0, 1.0)));
    }

    pub(crate) fn push_pointer_button(&self, button: PointerButtonId, pressed: bool) {
        let mut state = self.lock();
        if !state.pointer_available {
            return;
        }
        if state.pending_buttons.len() >= MAX_PENDING_POINTER_BUTTONS {
            state.pending_buttons.pop_front();
        }
        state.pending_buttons.push_back((button, pressed));
    }

    pub(crate) fn push_pointer_scroll(&self, dx: f32, dy: f32) {
        if !dx.is_finite() || !dy.is_finite() {
            return;
        }
        let mut state = self.lock();
        if !state.pointer_available || (state.view.showing.is_none() && !state.overlay_visible) {
            return;
        }
        state.pending_scroll[0] += dx;
        state.pending_scroll[1] += dy;
    }

    pub(crate) fn take_pointer_motion(&self) -> Option<(u32, f32, f32)> {
        self.lock().pending_motion.take()
    }

    pub(crate) fn take_pointer_button(&self) -> Option<(PointerButtonId, bool)> {
        self.lock().pending_buttons.pop_front()
    }

    pub(crate) fn take_pointer_scroll(&self) -> Option<(f32, f32)> {
        let mut state = self.lock();
        let [dx, dy] = state.pending_scroll;
        if dx.abs() < 1e-4 && dy.abs() < 1e-4 {
            return None;
        }
        state.pending_scroll = [0.0; 2];
        Some((dx, dy))
    }

    /// Marks whether the current session negotiated `KEYBOARD_V1`.
    pub(crate) fn set_keyboard_available(&self, available: bool) {
        {
            let mut state = self.lock();
            state.keyboard_available = available;
            if !available {
                state.pending_keys.clear();
            }
        }
        self.change(|view| view.keyboard_available = available);
    }

    /// True when the connected PC supports `KEYBOARD_V1`.
    pub(crate) fn keyboard_available(&self) -> bool {
        self.lock().keyboard_available
    }

    /// Queues a Linux evdev key press or release for reliable delivery on TCP.
    pub(crate) fn push_key_event(&self, key: u16, pressed: bool) {
        let mut state = self.lock();
        if !state.keyboard_available {
            return;
        }
        if state.pending_keys.len() >= MAX_PENDING_KEY_EVENTS {
            state.pending_keys.pop_front();
        }
        state.pending_keys.push_back((key, pressed));
    }

    /// Takes the next queued key event, if any.
    pub(crate) fn take_key_event(&self) -> Option<(u16, bool)> {
        self.lock().pending_keys.pop_front()
    }

    pub(crate) fn end_session(&self) {
        self.begin_session(false);
    }

    pub(crate) fn set_monitors(&self, monitors: Vec<DesktopMonitor>) {
        self.change(|view| view.monitors = monitors);
    }

    /// The stream now shows desktop `source_id`, or immersive content.
    pub(crate) fn set_showing(&self, source_id: Option<u32>) {
        self.change(|view| view.showing = source_id);
    }

    pub(crate) fn view(&self) -> DesktopView {
        self.lock().view.clone()
    }

    /// The user picked `source_id`; false when it is not listed.
    pub(crate) fn select(&self, source_id: u32) -> bool {
        let mut state = self.lock();
        let listed = state.view.available
            && state
                .view
                .monitors
                .iter()
                .any(|monitor| monitor.id == source_id);
        if listed {
            state.select = Some(source_id);
        }
        listed
    }

    /// The selection the worker has to send, once.
    pub(crate) fn take_selection(&self) -> Option<u32> {
        self.lock().select.take()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn monitor(id: u32, name: &str) -> DesktopMonitor {
        DesktopMonitor {
            id,
            name: name.into(),
            width: 1_920,
            height: 1_080,
            refresh_millihz: 60_000,
        }
    }

    #[test]
    fn selections_need_a_desktop_session_and_a_listed_monitor() {
        let desktop = DesktopHandle::default();
        assert!(!desktop.select(1), "no session");
        desktop.begin_session(true);
        let start = desktop.view().revision;
        desktop.set_monitors(vec![monitor(1, "DP-1"), monitor(2, "HDMI-A-1")]);
        desktop.set_showing(Some(1));
        let view = desktop.view();
        assert!(view.available);
        assert_eq!(view.showing, Some(1));
        assert_ne!(view.revision, start);
        // Same list again: nothing changed.
        desktop.set_monitors(vec![monitor(1, "DP-1"), monitor(2, "HDMI-A-1")]);
        assert_eq!(desktop.view().revision, view.revision);
        assert!(!desktop.select(9));
        assert!(desktop.select(2));
        assert_eq!(desktop.take_selection(), Some(2));
        assert_eq!(desktop.take_selection(), None);
        // The session ends: the list and any pending pick are gone.
        assert!(desktop.select(1));
        desktop.end_session();
        assert_eq!(desktop.take_selection(), None);
        let view = desktop.view();
        assert!(!view.available && view.monitors.is_empty() && view.showing.is_none());
    }
}
