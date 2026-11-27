//! In-headset menu (UX-8): a quad layer opened by holding right-controller B,
//! operated with a laser from either controller.
//!
//! Runs on the XR thread through [`snail_openxr_client::OverlayClient`] and
//! only does cheap work there: the B-hold gesture ([`hold`]), what the PC
//! receives ([`gate`]), ray casting ([`geometry`], [`pointer`]) and layer
//! poses. Pixels are produced by the menu thread ([`render`]) and uploaded by
//! the frame loop only when they change.
//!
//! With the GPU «Gota» layer (BUB-6) the menu is «Rocío» ([`rocio`]): liquid
//! drops next to a lens, and the panel is the lens screen. Without it (plan B)
//! the panel keeps the UX-9 sidebar layout.
//!
//! The controller watch (BUB-7, [`watch`]) is a second «Gota» layer over the
//! watch hand's controller, shown by looking at it and operated with the
//! other hand's laser.

mod aim_filter;
mod battery;
mod click_hold;
mod clock;
mod gate;
mod geometry;
mod goo_demo;
mod hold;
mod keyboard;
mod keyboard_presence;
mod menu_button;
mod model;
mod pointer;
mod render;
mod rocio;
mod screen;
mod streamers;
mod streamers_face;
mod theme_wave;
mod watch;
mod watch_face;

use std::sync::Arc;

use snail_core::{touch_plus_buttons, ControllerId, HapticPulse, ReferenceSpaceGeneration};
use snail_openxr_client::{
    DesktopShape, DisplayRefresh, GooLayerSpec, GooQuad, GooUniforms, OverlayClient,
    OverlayFrameInput, OverlayFrameOutput, OverlayImage, OverlayLayerSpec, OverlayQuad, RigidPose,
};
use snail_protocol::PointerButtonId;
use snail_ui::{Appearance, Canvas, Color, Point, PointerInput, Rect};

use crate::desktop::{DesktopHandle, DesktopOverlayUpdate};
use crate::network::VideoHandoff;

use aim_filter::DesktopAimFilter;
use click_hold::{ClickInput, ClickStabilizer, CursorPoint};
use gate::{HandGate, InputGate};
use hold::{HoldGesture, HoldTiming};
use keyboard_presence::{KeyboardPresence, PresenceFrame};
use menu_button::{MenuButton, MenuButtonEvent, SpaceDragSignal};
use pointer::{LaserPointer, TriggerLatch, LEFT, RIGHT};
use render::{MenuEvent, MenuRenderer, RocioAtlas, RING_SIZE, RING_STEPS};
use rocio::{Bubble, Rocio, Target};
use streamers::{StreamersBubble, StreamersTarget};
use streamers_face::{
    Control, SaveView, StatusView, StreamersAtlas, StreamersContent, StreamersFaceThread,
    StreamersValues,
};
use theme_wave::ThemeWave;
use watch::{Watch, WatchDrop};
use watch_face::{WatchAtlas, WatchFaceThread};

#[cfg_attr(not(target_os = "android"), allow(unused_imports))] // Built by android_main.
pub(crate) use battery::BatterySource;
#[cfg_attr(not(target_os = "android"), allow(unused_imports))] // Built by android_main.
pub(crate) use render::MenuLinks;
pub(crate) use render::RendererSetup as MenuSetup;

const PANEL: usize = 0;
const BEAM: usize = 1;
const CURSOR: usize = 2;
const RING: usize = 3;
const KEYBOARD: usize = 4;
const KEYBOARD_BUBBLE: usize = 5;
const BEAM_2: usize = 6;
const CURSOR_2: usize = 7;

/// «Gota» layers: the Rocío menu, the watch, the «Streamers» bubble, then
/// the `debug=goo` demo.
/// Left Menu (≡) button bit: owned by the overlay while it is supported.
const MENU: u16 = touch_plus_buttons::MENU as u16;
const GOO_MENU: usize = 0;
const GOO_WATCH: usize = 1;
const GOO_STREAMERS: usize = 2;
const GOO_DEMO: usize = 3;
/// Right-stick flick that steps through the drops, and its re-arm.
const STICK_STEP: f32 = 0.7;
const STICK_REARM: f32 = 0.3;

/// Panel size in metres (1280×800 px, ~26 px per degree at 1.1 m).
const PANEL_SIZE: [f32; 2] = [1.0, 0.625];
const PANEL_DISTANCE: f32 = 1.1;
/// Panel centre below eye level, so it sits where the gaze rests.
const PANEL_DROP: f32 = 0.12;
const BEAM_WIDTH: f32 = 0.004;
/// Beam length when it misses the panel.
const BEAM_IDLE_LENGTH: f32 = 0.6;
const BEAM_PIXELS: [u32; 2] = [16, 256];
const CURSOR_SIZE: f32 = 0.024;
/// The cursor on the watch, seen from 35 cm instead of 1 m.
const WATCH_CURSOR_SIZE: f32 = 0.01;
const CURSOR_PIXELS: u32 = 64;
/// Cursor offset towards the viewer so it never hides behind the panel.
const CURSOR_LIFT: f32 = 0.002;
const RING_DIAMETER: f32 = 0.08;
/// Ring centre above the right controller's aim origin.
const RING_LIFT: f32 = 0.07;
/// Default in-VR desktop overlay width (metres) and placement.
const VR_DESKTOP_DEFAULT_WIDTH: f32 = 1.4;
const VR_DESKTOP_MIN_WIDTH: f32 = 0.5;
const VR_DESKTOP_MAX_WIDTH: f32 = 3.0;
const VR_DESKTOP_DEFAULT_DISTANCE: f32 = 1.35;
const VR_DESKTOP_DEFAULT_DROP: f32 = 0.08;
const VR_DESKTOP_MIN_DIST: f32 = 0.5;
const VR_DESKTOP_MAX_DIST: f32 = 3.5;
const VR_DESKTOP_MIN_HEAD_DIST: f32 = 0.35;
/// Grip hysteresis for grabbing and moving the in-VR desktop screen.
const GRAB_PRESS: f32 = 0.65;
const GRAB_RELEASE: f32 = 0.45;
const GRAB_DISTANCE_SPEED: f32 = 1.2;
const GRAB_RESIZE_SPEED: f32 = 0.9;

/// Watch laser trigger: press and release (like the menu laser).
const WATCH_PRESS: f32 = 0.6;
const WATCH_RELEASE: f32 = 0.4;

const ENTRY_MASK_TRIGGER: u8 = 0x01;
const ENTRY_MASK_RIGHT_CLICK: u8 = 0x02;
const ENTRY_MASK_MIDDLE_CLICK: u8 = 0x04;

#[derive(Clone, Copy, Debug)]
struct VrDesktopGrab {
    hand: usize,
    distance: f32,
    /// Grabbed point in screen-local metres (`z = 0` on the screen, `z != 0`
    /// when grabbed via the anchored virtual keyboard).
    local_offset: [f32; 3],
}

/// Menu state machine and XR-thread side of the overlay.
pub(crate) struct MenuOverlay {
    timing: HoldTiming,
    hold: HoldGesture,
    menu_button: MenuButton,
    /// Synthetic left-hand bits of the space drag (MB-2).
    space_drag: SpaceDragSignal,
    /// Drag was effective last frame (setting on and negotiated).
    space_drag_was_on: bool,
    gate: InputGate,
    pointer: LaserPointer,
    renderer: MenuRenderer,
    open: bool,
    panel_pose: RigidPose,
    panel_generation: Option<ReferenceSpaceGeneration>,
    /// In-VR desktop screen overlay toggled by tapping the left Menu button (≡) or the watch.
    vr_desktop_open: bool,
    vr_desktop_pose: RigidPose,
    vr_desktop_size: [f32; 2],
    vr_desktop_generation: Option<ReferenceSpaceGeneration>,
    vr_desktop_session_gen: Option<u64>,
    vr_desktop_grab: Option<VrDesktopGrab>,
    prev_grip_pressed: [bool; 2],
    vr_was_aiming: [bool; 2],
    vr_entry_blocked_mask: [u8; 2],
    last_published_vr_overlay: Option<DesktopOverlayUpdate>,
    last_time_ns: Option<u64>,
    last_pointer: Option<PointerInput>,
    requested_ring: Option<u16>,
    beam: Arc<OverlayImage>,
    cursor: Arc<OverlayImage>,
    opens: u64,
    /// Refresh rate saved in the settings, requested once the runtime has
    /// reported what it supports.
    startup_refresh: Option<f32>,
    /// Last refresh state sent to the menu thread.
    reported_refresh: Option<DisplayRefresh>,
    /// Opens by itself once the headset pose is known.
    open_at_start: bool,
    /// Desktop screen size and shape, handed to the loop every frame.
    desktop_layout: snail_openxr_client::DesktopLayout,
    /// Shared video handoff updated with the runtime's real display refresh rate (`FX-4`).
    video: Option<VideoHandoff>,
    /// Shared desktop handle for forwarding desktop laser pointer events (`POINTER_V1`).
    desktop: Option<DesktopHandle>,
    desktop_left: bool,
    /// `debug=goo`: demo scene on a «Gota» layer (BUB-5).
    goo_demo: Option<goo_demo::GooDemo>,
    /// The «Rocío» drops (BUB-6).
    rocio: Rocio,
    /// Layout last sent to the menu thread (`true` = Rocío).
    rocio_layout: Option<bool>,
    /// Drop whose screen the menu thread was asked to show.
    shown_bubble: Option<Bubble>,
    atlas: Option<RocioAtlas>,
    /// Uniforms drawn last, reused on the idle frames drawn at half rate.
    goo_uniforms: Option<GooUniforms>,
    goo_frames: u64,
    rocio_primary: bool,
    /// Drop picked with the stick, and whether a flick can step again.
    stick_focus: Option<Bubble>,
    stick_armed: bool,
    stick_click: bool,
    last_rocio_on_lens: bool,
    desktop_right: bool,
    desktop_middle: bool,
    /// Steady clicks on the desktop (plan `LASER_CLICK_HOLD_PLAN.md`) and the
    /// hand it is tracking.
    click: ClickStabilizer,
    click_hand: Option<usize>,
    /// The controller watch (BUB-7) and the thread painting its face.
    watch: Watch,
    watch_face: Option<WatchFaceThread>,
    /// Battery reader kept while the watch is off, for when Settings turn
    /// it on (BUB-8).
    watch_battery: Option<BatterySource>,
    watch_atlas: Option<WatchAtlas>,
    /// VR brightness of Settings (brightness plan): the world, the monitor
    /// and the keyboard; never this menu, the watch or the laser.
    brightness: crate::settings::Brightness,
    /// Appearance picked in Settings (BUB-8), and the wave of each «Gota»
    /// layer towards it, started when its new atlas arrives.
    appearance: Appearance,
    menu_theme: ThemeWave,
    watch_theme: ThemeWave,
    /// Cached watch uniforms `(atlas_revision, uniforms)` reused while settled.
    watch_uniforms: Option<(u64, GooUniforms)>,
    /// The watch laser may press: its trigger was released on the watch.
    watch_armed: bool,
    watch_primary: bool,
    /// Virtual keyboard anchored below the virtual desktop screen (`KEYBOARD_V1`).
    keyboard_presence: KeyboardPresence,
    keyboard: keyboard::KeyboardState,
    last_keyboard_visual: Option<keyboard::KeyboardVisualState>,
    last_keyboard_bubble_visual: Option<keyboard::KeyboardBubbleVisualState>,
    /// Independent per-hand trigger latches for two-handed typing and bubble taps.
    hand_triggers: [TriggerLatch; 2],
    /// Tracks transitions out of standalone desktop mode into VR apps.
    was_standalone_desktop: bool,
    /// Light smoothing of both lasers while a desktop screen is shown (plan
    /// `LASER_MOUSE_SMOOTHING_PLAN.md`).
    aim_filter: DesktopAimFilter,
    /// The «Streamers» bubble (RFC-0010): clips and the OBS mirror.
    streamers: StreamersUi,
}

/// XR-thread state of the «Streamers» bubble and its link to the PC.
struct StreamersUi {
    bubble: StreamersBubble,
    face: Option<StreamersFaceThread>,
    atlas: Option<StreamersAtlas>,
    theme: ThemeWave,
    uniforms: Option<(u64, GooUniforms)>,
    goo_frames: u64,
    language: snail_ui::Language,
    remote: Option<crate::remote_settings::RemoteSettingsHandle>,
    seen_session_generation: u64,
    /// Remote revision last read, and what it said.
    seen_revision: u64,
    server: Option<StreamersValues>,
    codecs: u8,
    status: StatusView,
    available: bool,
    /// Values changed here and not yet confirmed by a snapshot.
    local: Option<StreamersValues>,
    last_update_request: Option<u32>,
    /// Changes waiting for the settings channel (one update at a time).
    queued: Vec<snail_protocol::SettingEntry>,
    save: SaveView,
    /// Request number of the save started here.
    save_request: Option<u32>,
    save_done_at: Option<f64>,
    hover: Option<Control>,
    help: bool,
    armed: bool,
    primary: bool,
    /// Hand and slider stop dragged with the trigger held, sent on release.
    dragging: Option<(usize, u8)>,
    shown: bool,
    /// Space drag switch (Quest-local setting, saved by the render thread).
    space_drag: bool,
    /// The session negotiated `SPACE_DRAG_V1`.
    space_drag_session: bool,
    /// The switch was flipped here and the setting still has to be saved.
    space_drag_changed: Option<bool>,
}

impl StreamersUi {
    fn new(
        remote: Option<crate::remote_settings::RemoteSettingsHandle>,
        appearance: Appearance,
        reduce_motion: bool,
        language: snail_ui::Language,
    ) -> Self {
        let face = remote
            .as_ref()
            .and_then(|_| match StreamersFaceThread::spawn() {
                Ok(thread) => Some(thread),
                Err(error) => {
                    log::error!("SnailXR streamers bubble disabled: {error}");
                    None
                }
            });
        Self {
            bubble: StreamersBubble::new(false, reduce_motion),
            face,
            atlas: None,
            theme: ThemeWave::new(appearance),
            uniforms: None,
            goo_frames: 0,
            language,
            remote,
            seen_session_generation: 0,
            seen_revision: u64::MAX,
            server: None,
            codecs: snail_protocol::ClipCodec::H264.bit(),
            status: StatusView::default(),
            available: false,
            local: None,
            last_update_request: None,
            queued: Vec::new(),
            save: SaveView::Idle,
            save_request: None,
            save_done_at: None,
            hover: None,
            help: false,
            armed: false,
            primary: false,
            dragging: None,
            shown: false,
            space_drag: false,
            space_drag_session: false,
            space_drag_changed: None,
        }
    }

    /// Values shown: local edits over the PC's.
    fn values(&self) -> Option<StreamersValues> {
        self.local.or(self.server)
    }
}

/// What the «Streamers» bubble did this frame.
#[derive(Clone, Debug, Default)]
struct StreamersOutcome {
    /// Hand whose laser is on the bubble.
    claimed: Option<usize>,
    quad: Option<GooQuad>,
    beam: Option<OverlayQuad>,
    cursor: Option<OverlayQuad>,
}

/// Anchored keyboard and bubble poses computed from the current desktop screen.
#[derive(Clone, Copy, Debug)]
struct KeyboardAnchor {
    kbd_pose: RigidPose,
    kbd_size: [f32; 2],
    bubble_pose: RigidPose,
    bubble_diameter: f32,
}

impl KeyboardAnchor {
    fn below_desktop(shape: DesktopShape) -> Self {
        let (kbd_pose, kbd_size) =
            geometry::keyboard_below_desktop(shape, keyboard::KEYBOARD_ASPECT);
        let (bubble_pose, bubble_diameter) = geometry::keyboard_bubble_below_desktop(shape);
        Self {
            kbd_pose,
            kbd_size,
            bubble_pose,
            bubble_diameter,
        }
    }

    fn below_quad(pose: RigidPose, size: [f32; 2]) -> Self {
        let (kbd_pose, kbd_size) =
            geometry::keyboard_below_quad(pose, size, keyboard::KEYBOARD_ASPECT);
        let (bubble_pose, bubble_diameter) = geometry::keyboard_bubble_below_quad(pose, size);
        Self {
            kbd_pose,
            kbd_size,
            bubble_pose,
            bubble_diameter,
        }
    }

    fn rendered_keyboard(
        &self,
        k: keyboard_presence::KeyboardVisualTransform,
    ) -> (RigidPose, [f32; 2]) {
        let position =
            geometry::lerp_vec3(self.kbd_pose.position, self.bubble_pose.position, k.slide);
        (
            RigidPose {
                position,
                orientation: self.kbd_pose.orientation,
            },
            [self.kbd_size[0] * k.scale, self.kbd_size[1] * k.scale],
        )
    }

    fn rendered_bubble(&self, b: keyboard_presence::BubbleVisualTransform) -> (RigidPose, f32) {
        let offset_world = geometry::rotate(
            self.bubble_pose.orientation,
            [b.float_offset[0], b.float_offset[1], 0.0],
        );
        (
            RigidPose {
                position: geometry::add(self.bubble_pose.position, offset_world),
                orientation: self.bubble_pose.orientation,
            },
            (self.bubble_diameter * b.scale).max(1e-3),
        )
    }
}

/// Per-hand raycast target in standalone desktop or in-VR desktop overlay mode.
#[derive(Clone, Copy, Debug)]
enum DesktopTarget {
    Bubble(geometry::QuadHit),
    Keyboard {
        hit: geometry::QuadHit,
        pixel: [f32; 2],
    },
    Screen(geometry::DesktopHit),
    Nothing,
}

impl DesktopTarget {
    fn is_keyboard_or_bubble(self) -> bool {
        matches!(self, Self::Bubble(_) | Self::Keyboard { .. })
    }

    fn is_any_hit(self) -> bool {
        !matches!(self, Self::Nothing)
    }

    fn grab_hit(self) -> Option<(f32, geometry::Vec3)> {
        match self {
            Self::Bubble(h) | Self::Keyboard { hit: h, .. } => Some((h.distance, h.point)),
            Self::Screen(h) => Some((h.distance, h.point)),
            Self::Nothing => None,
        }
    }
}

/// What the watch did this frame.
#[derive(Clone, Copy, Debug, Default)]
struct WatchOutcome {
    /// Hand whose laser is on the watch: the menu and desktop lasers ignore
    /// it and its trigger does not reach the game.
    claimed: Option<usize>,
    /// The Monitor drop was pressed.
    monitor: bool,
    /// The Clip drop was pressed (RFC-0010 R8).
    clip: bool,
    /// The watch layer, composed after the menu (it is closer).
    quad: Option<GooQuad>,
}

impl WatchOutcome {
    fn gates(self) -> [HandGate; 2] {
        [LEFT, RIGHT].map(|hand| {
            if self.claimed == Some(hand) {
                HandGate::Trigger
            } else {
                HandGate::Open
            }
        })
    }
}

impl MenuOverlay {
    pub(crate) fn new(mut setup: MenuSetup) -> std::io::Result<Self> {
        let watch_settings = setup.settings.watch;
        let appearance = setup.settings.appearance;
        let mut watch_battery = setup.battery.take();
        let watch_face = if watch_settings.mode == crate::settings::WatchMode::Off {
            None
        } else {
            spawn_watch_face(appearance, watch_settings.clock, watch_battery.take())
        };
        let timing = HoldTiming::with_threshold(setup.settings.menu_hold.nanos());
        let startup_refresh = setup.settings.refresh_hz.map(f32::from);
        let open_at_start = setup.open_at_start;
        let desktop_layout = setup.settings.desktop.layout();
        let video = setup.links.as_ref().and_then(|links| links.video.clone());
        let desktop = setup.links.as_ref().and_then(|links| links.desktop.clone());
        let mut streamers = StreamersUi::new(
            setup.links.as_ref().map(|links| links.remote.clone()),
            appearance,
            setup.settings.reduce_motion,
            match setup.settings.language {
                crate::settings::Language::Spanish => snail_ui::Language::Spanish,
                crate::settings::Language::English => snail_ui::Language::English,
            },
        );
        streamers.space_drag = setup.settings.space_drag;
        let goo_demo = setup.settings.debug.goo.then(goo_demo::GooDemo::new);
        let mut rocio = Rocio::new(Bubble::Pc);
        rocio.set_reduce_motion(setup.settings.reduce_motion);
        let mut keyboard_presence = KeyboardPresence::new();
        keyboard_presence.set_reduce_motion(setup.settings.reduce_motion);
        let brightness = setup.settings.brightness;
        Ok(Self {
            timing,
            hold: HoldGesture::default(),
            menu_button: MenuButton::new(false),
            space_drag: SpaceDragSignal::default(),
            space_drag_was_on: false,
            gate: InputGate::default(),
            pointer: LaserPointer::default(),
            renderer: MenuRenderer::spawn(setup)?,
            open: false,
            panel_pose: RigidPose::IDENTITY,
            panel_generation: None,
            vr_desktop_open: false,
            vr_desktop_pose: RigidPose::IDENTITY,
            vr_desktop_size: [VR_DESKTOP_DEFAULT_WIDTH, VR_DESKTOP_DEFAULT_WIDTH * 9.0 / 16.0],
            vr_desktop_generation: None,
            vr_desktop_session_gen: None,
            vr_desktop_grab: None,
            prev_grip_pressed: [false; 2],
            vr_was_aiming: [false; 2],
            vr_entry_blocked_mask: [0; 2],
            last_published_vr_overlay: None,
            last_time_ns: None,
            last_pointer: None,
            requested_ring: None,
            beam: Arc::new(beam_image()),
            cursor: Arc::new(cursor_image()),
            opens: 0,
            startup_refresh,
            reported_refresh: None,
            open_at_start,
            desktop_layout,
            video,
            desktop,
            desktop_left: false,
            goo_demo,
            rocio,
            rocio_layout: None,
            shown_bubble: None,
            atlas: None,
            goo_uniforms: None,
            goo_frames: 0,
            rocio_primary: false,
            stick_focus: None,
            stick_armed: false,
            stick_click: false,
            last_rocio_on_lens: false,
            desktop_right: false,
            desktop_middle: false,
            click: ClickStabilizer::default(),
            click_hand: None,
            watch: Watch::new(watch_settings),
            watch_face,
            watch_battery,
            watch_atlas: None,
            brightness,
            appearance,
            menu_theme: ThemeWave::new(appearance),
            watch_theme: ThemeWave::new(appearance),
            watch_uniforms: None,
            watch_armed: false,
            watch_primary: false,
            keyboard_presence,
            keyboard: keyboard::KeyboardState::new(),
            last_keyboard_visual: None,
            last_keyboard_bubble_visual: None,
            hand_triggers: [TriggerLatch::default(); 2],
            was_standalone_desktop: false,
            aim_filter: DesktopAimFilter::default(),
            streamers,
        })
    }

    /// The controller watch: visibility, the other hand's laser on it and
    /// its scene (plan §5).
    fn frame_watch(
        &mut self,
        input: &OverlayFrameInput,
        output: &mut OverlayFrameOutput,
    ) -> WatchOutcome {
        let now = seconds(input);
        let seen_revision = self
            .watch_atlas
            .as_ref()
            .map_or(0, |atlas| atlas.image.revision);
        if let Some(atlas) = self
            .watch_face
            .as_ref()
            .and_then(|thread| thread.latest_since(seen_revision))
        {
            if self.watch_atlas.is_some() && self.watch.drawn(now) {
                self.watch_theme.follow(atlas.appearance, now);
            } else {
                self.watch_theme = ThemeWave::new(atlas.appearance);
            }
            self.watch_atlas = Some(atlas);
            self.watch_uniforms = None;
        }
        // The «Clip» drop follows the PC's clips (RFC-0010 R8).
        self.refresh_streamers(now);
        if let Some(face) = &self.watch_face {
            let ui = &self.streamers;
            let clips_on = ui.available && ui.values().is_some_and(|values| values.clips);
            face.set_clip(clips_on.then_some(watch_face::ClipBadge {
                recording: ui.status.recording,
                saving: ui.save == SaveView::Saving,
            }));
        }
        let config = self.watch.config();
        let grip = input.grip[config.hand.index()].filter(|_| input.focused);
        let head = input.head.filter(|_| input.focused);
        self.watch.update(grip, head, self.open, now);
        let mut outcome = WatchOutcome::default();
        let placed = grip
            .zip(head)
            .and_then(|(grip, head)| self.watch.place(grip, head));
        let (Some(atlas), Some(frame), true) = (&self.watch_atlas, placed, input.goo_available)
        else {
            self.watch.set_hovered(None, now);
            self.watch_armed = false;
            self.watch_primary = false;
            self.watch_uniforms = None;
            return outcome;
        };
        if !self.watch.drawn(now) {
            self.watch_armed = false;
            self.watch_primary = false;
            self.watch_uniforms = None;
            return outcome;
        }

        let laser = config.hand.laser();
        let trigger = input.inputs[laser].map_or(0.0, |input| input.trigger);
        let aim = input.aim[laser].filter(|_| input.focused);
        let hit = aim.and_then(|aim| {
            let direction = geometry::rotate(aim.orientation, [0.0, 0.0, -1.0]);
            let hit = geometry::ray_hit_quad(
                aim.position,
                direction,
                frame.layer_pose,
                watch::WATCH_SIZE_M,
            )
            .filter(|hit| hit.inside)?;
            let point = self.watch.plane_point(hit.local);
            let drop = self.watch.target(
                point,
                atlas.layout.battery.is_some(),
                atlas.layout.clip.is_some(),
                now,
            )?;
            Some((aim, hit, drop))
        });
        // A trigger already held when the laser arrives (a game's) is left
        // alone until it is released over the watch.
        match hit {
            None => self.watch_armed = false,
            Some(_) if trigger < WATCH_RELEASE => self.watch_armed = true,
            Some(_) => {}
        }
        let controller = if laser == LEFT {
            ControllerId::LEFT
        } else {
            ControllerId::RIGHT
        };
        let claimed = hit.filter(|_| self.watch_armed);
        let hovered = claimed.map(|(_, _, drop)| drop);
        if hovered.is_some() && hovered != self.watch.hovered() {
            output.haptics.push(pulse_hand(controller, 0.2, 8));
        }
        self.watch.set_hovered(hovered, now);
        let primary = if self.watch_primary {
            trigger > WATCH_RELEASE
        } else {
            trigger >= WATCH_PRESS
        };
        let pressed = primary && !self.watch_primary;
        self.watch_primary = primary;
        if let Some((aim, hit, drop)) = claimed {
            outcome.claimed = Some(laser);
            let eye = input.head.map_or([0.0; 3], |head| head.position);
            if let Some((pose, length)) = geometry::beam_pose(aim.position, hit.point, eye) {
                output
                    .foreground_quads
                    .push(OverlayQuad::new(BEAM, pose, [BEAM_WIDTH, length]));
            }
            let normal = geometry::rotate(frame.layer_pose.orientation, [0.0, 0.0, 1.0]);
            output.foreground_quads.push(OverlayQuad::new(
                CURSOR,
                RigidPose {
                    position: geometry::add(hit.point, geometry::scale(normal, CURSOR_LIFT)),
                    orientation: frame.layer_pose.orientation,
                },
                [WATCH_CURSOR_SIZE; 2],
            ));
            if pressed && drop == WatchDrop::Monitor {
                outcome.monitor = true;
                output.haptics.push(pulse_hand(controller, 0.5, 30));
            }
            if pressed && drop == WatchDrop::Clip {
                outcome.clip = true;
                output.haptics.push(pulse_hand(controller, 0.5, 30));
            }
        }
        let atlas_rev = atlas.image.revision;
        // Not cached during the wave, so the first settled frame repacks.
        let theme_moving = self.watch_theme.animating(now);
        let uniforms = match self.watch_uniforms {
            Some((rev, cached))
                if rev == atlas_rev && !self.watch.animating(now) && !theme_moving =>
            {
                Some(cached)
            }
            _ => {
                let center = self.watch.wave_center();
                let packed = self
                    .watch
                    .scene(self.watch_theme.current(), &atlas.layout, now)
                    .map(|scene| self.watch_theme.apply(scene, center, now).uniforms());
                self.watch_uniforms = packed.filter(|_| !theme_moving).map(|u| (atlas_rev, u));
                packed
            }
        };
        outcome.quad = uniforms.map(|uniforms| GooQuad {
            layer: GOO_WATCH,
            pose: frame.layer_pose,
            size: watch::WATCH_SIZE_M,
            uniforms,
        });
        outcome
    }

    /// The «Streamers» bubble (RFC-0010 §5): shown with the menu when the PC
    /// has clips and the OBS mirror; its laser, actions and scene.
    fn frame_streamers(
        &mut self,
        input: &OverlayFrameInput,
        laser_allowed: bool,
        output: &mut OverlayFrameOutput,
    ) -> StreamersOutcome {
        let now = seconds(input);
        let mut outcome = StreamersOutcome::default();
        self.refresh_streamers(now);
        let ui = &mut self.streamers;
        let wanted = self.open
            && ui.available
            && input.goo_available
            && ui.face.is_some()
            && ui.values().is_some();
        if wanted != ui.shown {
            ui.shown = wanted;
            ui.bubble.set_shown(wanted, now);
            if !wanted {
                if let Some((_, stop)) = ui.dragging.take() {
                    let change = snail_protocol::SettingEntry {
                        id: snail_protocol::SettingId::CLIP_SECONDS,
                        value: snail_protocol::SettingValue::Enum(stop),
                    };
                    ui.queued.retain(|queued| queued.id != change.id);
                    ui.queued.push(change);
                    if let Some(remote) = &ui.remote {
                        if let Ok(req) = remote.request_update(&ui.queued) {
                            ui.last_update_request = Some(req);
                            ui.queued.clear();
                        }
                    }
                }
            }
            ui.hover = None;
            ui.armed = false;
            ui.primary = false;
            ui.uniforms = None;
        }
        if !wanted {
            return outcome;
        }
        let seen = ui.atlas.as_ref().map_or(0, |atlas| atlas.image.revision);
        if let Some(atlas) = ui.face.as_ref().and_then(|face| face.latest_since(seen)) {
            if ui.atlas.is_some() {
                ui.theme.follow(atlas.appearance, now);
            } else {
                ui.theme = ThemeWave::new(atlas.appearance);
            }
            ui.atlas = Some(atlas);
            ui.uniforms = None;
        }
        let layer_pose = StreamersBubble::layer_pose(self.panel_pose, rocio::LAYER_CENTER);
        let controller = |hand| {
            if hand == LEFT {
                ControllerId::LEFT
            } else {
                ControllerId::RIGHT
            }
        };
        let eye = input.head.map_or([0.0; 3], |head| head.position);
        let normal = geometry::rotate(layer_pose.orientation, [0.0, 0.0, 1.0]);
        let mut changes: Vec<snail_protocol::SettingEntry> = Vec::new();
        let Some(values) = ui.values() else {
            return outcome;
        };

        if let Some((drag_hand, prev_stop)) = ui.dragging {
            let drag_trigger = input.inputs[drag_hand].map_or(0.0, |c| c.trigger);
            if laser_allowed && input.focused && drag_trigger > WATCH_RELEASE {
                outcome.claimed = Some(drag_hand);
                let mut stop = prev_stop;
                if let Some(aim) = input.aim[drag_hand] {
                    let direction = geometry::rotate(aim.orientation, [0.0, 0.0, -1.0]);
                    if let Some(hit) = geometry::ray_hit_quad(
                        aim.position,
                        direction,
                        layer_pose,
                        streamers::LAYER_SIZE_M,
                    ) {
                        let point = StreamersBubble::plane_point(hit.local);
                        if let Some(next_stop) = ui.bubble.slider_stop(point, now) {
                            stop = next_stop;
                        }
                        if let Some((pose, length)) =
                            geometry::beam_pose(aim.position, hit.point, eye)
                        {
                            outcome.beam = Some(OverlayQuad::new(BEAM, pose, [BEAM_WIDTH, length]));
                        }
                        outcome.cursor = Some(OverlayQuad::new(
                            CURSOR,
                            RigidPose {
                                position: geometry::add(
                                    hit.point,
                                    geometry::scale(normal, CURSOR_LIFT),
                                ),
                                orientation: layer_pose.orientation,
                            },
                            [CURSOR_SIZE; 2],
                        ));
                    }
                }
                ui.dragging = Some((drag_hand, stop));
                ui.hover = Some(Control::Length);
                if stop != prev_stop {
                    output.haptics.push(pulse_hand(controller(drag_hand), 0.1, 4));
                    ui.local = Some(StreamersValues {
                        seconds: stop,
                        ..values
                    });
                }
            } else {
                ui.dragging = None;
                ui.primary = false;
                changes.push(snail_protocol::SettingEntry {
                    id: snail_protocol::SettingId::CLIP_SECONDS,
                    value: snail_protocol::SettingValue::Enum(prev_stop),
                });
            }
        } else {
            // The nearest laser on the bubble claims it.
            let hit = if laser_allowed && input.focused {
                [LEFT, RIGHT]
                    .into_iter()
                    .filter_map(|hand| {
                        let aim = input.aim[hand]?;
                        let direction = geometry::rotate(aim.orientation, [0.0, 0.0, -1.0]);
                        let hit = geometry::ray_hit_quad(
                            aim.position,
                            direction,
                            layer_pose,
                            streamers::LAYER_SIZE_M,
                        )
                        .filter(|hit| hit.inside)?;
                        let point = StreamersBubble::plane_point(hit.local);
                        let target = ui.bubble.target(point, ui.help, now)?;
                        Some((hand, aim, hit, target))
                    })
                    .min_by(|a, b| a.2.distance.total_cmp(&b.2.distance))
            } else {
                None
            };
            let trigger = hit
                .and_then(|(hand, ..)| input.inputs[hand])
                .map_or(0.0, |input| input.trigger);
            match hit {
                None => ui.armed = false,
                Some(_) if trigger < WATCH_RELEASE => ui.armed = true,
                Some(_) => {}
            }
            let claimed = hit.filter(|_| ui.armed);
            let hovered = claimed.and_then(|(_, _, _, target)| match target {
                StreamersTarget::Control(control)
                    if streamers_control_enabled(
                        control.control,
                        values,
                        ui.codecs,
                        ui.space_drag_session,
                    ) =>
                {
                    Some(control.control)
                }
                _ => None,
            });
            if let Some((hand, ..)) = claimed {
                if hovered.is_some() && hovered != ui.hover {
                    output.haptics.push(pulse_hand(controller(hand), 0.15, 6));
                }
            }
            ui.hover = hovered;
            let primary = if ui.primary {
                trigger > WATCH_RELEASE
            } else {
                trigger >= WATCH_PRESS
            };
            let pressed = primary && !ui.primary;
            ui.primary = primary;
            if let Some((hand, aim, hit, target)) = claimed {
                outcome.claimed = Some(hand);
                if let Some((pose, length)) = geometry::beam_pose(aim.position, hit.point, eye) {
                    outcome.beam = Some(OverlayQuad::new(BEAM, pose, [BEAM_WIDTH, length]));
                }
                outcome.cursor = Some(OverlayQuad::new(
                    CURSOR,
                    RigidPose {
                        position: geometry::add(hit.point, geometry::scale(normal, CURSOR_LIFT)),
                        orientation: layer_pose.orientation,
                    },
                    [CURSOR_SIZE; 2],
                ));
                if pressed {
                    match target {
                        StreamersTarget::Bubble => {
                            output.haptics.push(pulse_hand(controller(hand), 0.4, 20));
                            ui.bubble.set_open(true, now);
                        }
                        StreamersTarget::Panel => {}
                        StreamersTarget::Control(control)
                            if streamers_control_enabled(
                                control.control,
                                values,
                                ui.codecs,
                                ui.space_drag_session,
                            ) =>
                        {
                            output.haptics.push(pulse_hand(controller(hand), 0.4, 20));
                            streamers_press(ui, hand, control, values, now, &mut changes);
                        }
                        StreamersTarget::Control(_) => {}
                    }
                }
            }
        }
        for change in changes {
            ui.queued.retain(|queued| queued.id != change.id);
            ui.queued.push(change);
        }
        if !ui.queued.is_empty() {
            if let Some(remote) = &ui.remote {
                if let Ok(req) = remote.request_update(&ui.queued) {
                    ui.last_update_request = Some(req);
                    ui.queued.clear();
                }
            }
        }

        // Picture and scene.
        let language = self
            .atlas
            .as_ref()
            .map_or(ui.language, |atlas| atlas.language);
        let estimate_ram = ui.local.is_some() || ui.dragging.is_some();
        let shown_values = ui.values();
        if let (Some(face), Some(shown_values)) = (ui.face.as_mut(), shown_values) {
            face.show(
                self.appearance,
                StreamersContent {
                    language,
                    values: shown_values,
                    codecs: ui.codecs,
                    status: ui.status,
                    save: ui.save,
                    hover: ui.hover,
                    help: ui.help,
                    estimate_ram,
                    space_drag: ui.space_drag,
                    space_drag_available: ui.space_drag_session,
                },
            );
        }
        let Some(atlas) = &ui.atlas else {
            return outcome;
        };
        let atlas_rev = atlas.image.revision;
        let theme_moving = ui.theme.animating(now);
        ui.goo_frames += 1;
        let settled = !ui.bubble.springs_moving(now) && !theme_moving;
        let uniforms = match ui.uniforms {
            Some((rev, cached))
                if rev == atlas_rev
                    && ((!ui.bubble.animating(now) && !theme_moving)
                        || (settled && !cached.has_wave() && ui.goo_frames % 2 == 1)) =>
            {
                Some(cached)
            }
            _ => {
                let center = ui.bubble.wave_center(now);
                let packed = ui
                    .bubble
                    .scene(ui.theme.current(), now)
                    .map(|scene| ui.theme.apply(scene, center, now).uniforms());
                ui.uniforms = packed.filter(|_| !theme_moving).map(|u| (atlas_rev, u));
                packed
            }
        };
        outcome.quad = uniforms.map(|uniforms| GooQuad {
            layer: GOO_STREAMERS,
            pose: layer_pose,
            size: streamers::LAYER_SIZE_M,
            uniforms,
        });
        outcome
    }

    /// The watch's «Clip» drop: same request as the bubble's button.
    fn save_clip_from_watch(&mut self, now: f64) {
        let ui = &mut self.streamers;
        if !ui.available || !ui.values().is_some_and(|values| values.clips) {
            return;
        }
        if let Some(remote) = &ui.remote {
            match remote.request_clip_save() {
                Ok(request) => {
                    ui.save_request = Some(request);
                    ui.save = SaveView::Saving;
                    ui.save_done_at = None;
                    log::info!("SnailXR: clip requested from the watch");
                }
                Err(crate::remote_settings::UpdateRefused::Busy) if ui.save_request.is_some() => {
                    ui.save = SaveView::Saving;
                    ui.save_done_at = None;
                }
                Err(_) => {
                    ui.save = SaveView::Busy;
                    ui.save_done_at = Some(now);
                }
            }
        }
    }

    /// Reads what the PC reported when the settings handle changed.
    fn refresh_streamers(&mut self, now: f64) {
        let ui = &mut self.streamers;
        if ui
            .save_done_at
            .is_some_and(|done_at| now - done_at >= 6.0)
        {
            ui.save = SaveView::Idle;
            ui.save_done_at = None;
        }
        let Some(remote_handle) = ui.remote.as_ref().cloned() else {
            return;
        };
        remote_handle.expire_stale_save(
            std::time::Duration::from_secs(10),
            std::time::Duration::from_secs(60),
        );
        let session_gen = remote_handle.session_generation();
        if session_gen != ui.seen_session_generation {
            ui.seen_session_generation = session_gen;
            ui.seen_revision = u64::MAX;
            ui.local = None;
            ui.last_update_request = None;
            ui.queued.clear();
            ui.dragging = None;
            ui.save = SaveView::Idle;
            ui.save_request = None;
            ui.save_done_at = None;
            ui.status = StatusView::default();
            ui.codecs = snail_protocol::ClipCodec::H264.bit();
            ui.help = false;
            ui.hover = None;
            ui.armed = false;
            ui.primary = false;
        }
        let revision = remote_handle.revision();
        if revision != ui.seen_revision {
            ui.seen_revision = revision;
            let remote = remote_handle.snapshot();
            ui.available = remote.available && remote.streamers.available;
            ui.space_drag_session = remote.streamers.space_drag;
            ui.server = remote.snapshot.as_ref().and_then(streamers_values);
            if ui.local.is_some()
                && ui.queued.is_empty()
                && ui.dragging.is_none()
                && remote.pending.is_none()
            {
                let finished = match remote.last_result.as_ref() {
                    Some(result) if Some(result.request) == ui.last_update_request => {
                        result.revision == 0
                            || remote
                                .snapshot
                                .as_ref()
                                .is_some_and(|snap| snap.revision >= result.revision)
                    }
                    _ => true,
                };
                if finished {
                    ui.local = None;
                    ui.last_update_request = None;
                }
            }
            if let Some(status) = remote.streamers.status {
                ui.codecs = status.codecs;
                ui.status = StatusView {
                    recording: status
                        .flags
                        .contains(snail_protocol::StreamersFlags::RECORDING),
                    paused: status
                        .flags
                        .contains(snail_protocol::StreamersFlags::PAUSED),
                    obs_connected: status
                        .flags
                        .contains(snail_protocol::StreamersFlags::OBS_CONNECTED),
                    mirror_fps: status.mirror_fps_x10 / 10,
                    buffered_s: status.buffered_ms / 1_000,
                    ram_mb: status.ram_kib / 1_024,
                };
            }
            if let Some(outcome) = remote
                .streamers
                .last_save
                .filter(|outcome| Some(outcome.request) == ui.save_request)
            {
                ui.save_request = None;
                ui.save = match outcome.result {
                    snail_protocol::ClipResult::Saved => SaveView::Saved(
                        remote
                            .streamers
                            .status
                            .map_or(0, |s| s.last_clip_ms.div_ceil(1_000)),
                    ),
                    snail_protocol::ClipResult::Empty => SaveView::Empty,
                    snail_protocol::ClipResult::Busy => SaveView::Busy,
                    snail_protocol::ClipResult::Disabled => SaveView::Idle,
                    _ => SaveView::Failed,
                };
                ui.save_done_at = (ui.save != SaveView::Idle).then_some(now);
            } else if remote
                .streamers
                .save
                .is_some_and(|save| Some(save.request) == ui.save_request)
            {
                ui.save = SaveView::Saving;
                ui.save_done_at = None;
            } else if ui.save_request.is_some() {
                ui.save_request = None;
                ui.save = SaveView::Idle;
                ui.save_done_at = None;
            }
            if !ui.available {
                ui.local = None;
                ui.last_update_request = None;
                ui.queued.clear();
                ui.dragging = None;
                ui.save = SaveView::Idle;
                ui.save_request = None;
                ui.save_done_at = None;
                ui.status = StatusView::default();
                ui.codecs = snail_protocol::ClipCodec::H264.bit();
            }
        }
        if ui.available && !ui.queued.is_empty() {
            if let Ok(req) = remote_handle.request_update(&ui.queued) {
                ui.last_update_request = Some(req);
                ui.queued.clear();
            }
        }
    }

    /// New watch settings from the menu (BUB-8): mode and hand apply at
    /// once, the face is repainted with the hour format, and the face
    /// thread starts the first time the watch is turned on.
    fn set_watch(&mut self, settings: crate::settings::WatchSettings) {
        let reset_laser = settings.hand != self.watch.config().hand
            || settings.mode == crate::settings::WatchMode::Off;
        self.watch.set_config(settings);
        self.watch_uniforms = None;
        if reset_laser {
            self.watch_armed = false;
            self.watch_primary = false;
        }
        match &self.watch_face {
            Some(face) => face.set_style(self.appearance, settings.clock),
            None if settings.mode != crate::settings::WatchMode::Off => {
                self.watch_face =
                    spawn_watch_face(self.appearance, settings.clock, self.watch_battery.take());
            }
            None => {}
        }
    }

    /// The watch's Monitor drop: the desktop screen comes back in front of
    /// the user, shown if it was hidden (plan §5.1).
    fn press_monitor(
        &mut self,
        input: &OverlayFrameInput,
        overlay_supported: bool,
        output: &mut OverlayFrameOutput,
    ) {
        log::info!("SnailXR watch: Monitor pressed");
        self.close(output);
        output.desktop_recenter = true;
        if input.desktop_shape.is_some() || !overlay_supported || self.desktop.is_none() {
            return;
        }
        if self.vr_desktop_open {
            self.vr_desktop_grab = None;
            self.release_desktop_buttons();
            self.place_vr_desktop(input);
            self.publish_vr_desktop(true);
        } else {
            self.open_vr_desktop(input, output);
        }
    }

    fn open(&mut self, input: &OverlayFrameInput, output: &mut OverlayFrameOutput) {
        self.open = true;
        self.opens += 1;
        self.place_panel(input);
        self.release_desktop_buttons();
        self.pointer.arm_after_release();
        self.last_pointer = None;
        self.rocio.open(seconds(input));
        self.rocio_primary = true; // a held trigger does not choose a drop
        self.stick_focus = None;
        self.stick_armed = false;
        self.stick_click = true;
        self.last_rocio_on_lens = false;
        self.goo_uniforms = None;
        self.renderer.set_visible(true);
        output.haptics.push(pulse(0.6, 50));
        log::info!("SnailXR menu opened (#{})", self.opens);
    }

    fn close(&mut self, output: &mut OverlayFrameOutput) {
        if !self.open {
            return;
        }
        self.open = false;
        self.rocio.set_hovered(None, 0.0);
        self.pointer.release();
        // Clears hover/press so the next opening starts clean.
        self.renderer.send_pointer(PointerInput::default());
        self.renderer.set_visible(false);
        self.last_pointer = None;
        output.haptics.push(pulse(0.3, 30));
        log::info!("SnailXR menu closed");
    }

    fn place_panel(&mut self, input: &OverlayFrameInput) {
        let head = input.head.unwrap_or(RigidPose::IDENTITY);
        // Where the user looks, also lying down (gaze recenter plan §2).
        self.panel_pose = geometry::place_in_gaze(head, PANEL_DISTANCE, PANEL_DROP);
        self.panel_generation = Some(input.reference_space_generation);
    }

    /// Laser, cursor and pointer events while the menu is open.
    fn point(&mut self, input: &OverlayFrameInput, dt: f32, output: &mut OverlayFrameOutput) {
        let available = input.aim.map(|aim| aim.is_some());
        let buttons = self.pointer.update(input.inputs, available, dt);
        let Some(aim) = input.aim[buttons.hand].filter(|_| input.focused) else {
            self.send_pointer(PointerInput::default());
            return;
        };
        let direction = geometry::rotate(aim.orientation, [0.0, 0.0, -1.0]);
        let hit = geometry::ray_hit_quad(aim.position, direction, self.panel_pose, PANEL_SIZE)
            .filter(|hit| hit.inside);
        let tip = hit.map_or_else(
            || geometry::add(aim.position, geometry::scale(direction, BEAM_IDLE_LENGTH)),
            |hit| hit.point,
        );
        let eye = input.head.map_or([0.0; 3], |head| head.position);
        if let Some((pose, length)) = geometry::beam_pose(aim.position, tip, eye) {
            output
                .quads
                .push(OverlayQuad::new(BEAM, pose, [BEAM_WIDTH, length]));
        }
        let position = hit.map(|hit| {
            let normal = geometry::rotate(self.panel_pose.orientation, [0.0, 0.0, 1.0]);
            output.quads.push(OverlayQuad::new(
                CURSOR,
                RigidPose {
                    position: geometry::add(hit.point, geometry::scale(normal, CURSOR_LIFT)),
                    orientation: self.panel_pose.orientation,
                },
                [CURSOR_SIZE; 2],
            ));
            let [x, y] = geometry::local_to_pixel(
                hit.local,
                PANEL_SIZE,
                [render::PANEL_WIDTH, render::PANEL_HEIGHT],
            );
            Point::new(x, y)
        });
        self.send_pointer(PointerInput {
            position,
            primary: buttons.primary,
            scroll: buttons.scroll,
        });
    }

    /// The Rocío menu while open: drops, lens screen, laser and stick.
    fn frame_rocio(&mut self, input: &OverlayFrameInput, dt: f32, output: &mut OverlayFrameOutput) {
        let now = seconds(input);
        let seen_atlas = self.atlas.as_ref().map_or(0, |atlas| atlas.image.revision);
        if let Some(atlas) = self.renderer.atlas_since(seen_atlas) {
            if self.atlas.is_some() {
                self.menu_theme.follow(atlas.appearance, now);
            } else {
                self.menu_theme = ThemeWave::new(atlas.appearance);
            }
            self.atlas = Some(atlas);
        }
        let available = input.aim.map(|aim| aim.is_some());
        let buttons = self.pointer.update(input.inputs, available, dt);
        let controller = if buttons.hand == LEFT {
            ControllerId::LEFT
        } else {
            ControllerId::RIGHT
        };
        for cue in self.rocio.advance(now) {
            let milliseconds = (cue.duration_s() * 1000.0).round() as u64;
            output
                .haptics
                .push(pulse_hand(controller, cue.amplitude(), milliseconds));
        }

        let mut target = Target::Nothing;
        let mut beam_quad = None;
        let mut cursor_quad = None;
        if let Some(aim) = input.aim[buttons.hand].filter(|_| input.focused) {
            let direction = geometry::rotate(aim.orientation, [0.0, 0.0, -1.0]);
            let hit = geometry::ray_hit_quad(
                aim.position,
                direction,
                self.panel_pose,
                rocio::GOO_SIZE_M,
            )
            .filter(|hit| hit.inside);
            if let Some(hit) = hit {
                target = self.rocio.target(rocio::from_layer_local(hit.local), now);
            }
            let on_menu = hit.filter(|_| target != Target::Nothing);
            let tip = on_menu.map_or_else(
                || geometry::add(aim.position, geometry::scale(direction, BEAM_IDLE_LENGTH)),
                |hit| hit.point,
            );
            let eye = input.head.map_or([0.0; 3], |head| head.position);
            if let Some((pose, length)) = geometry::beam_pose(aim.position, tip, eye) {
                beam_quad = Some(OverlayQuad::new(BEAM, pose, [BEAM_WIDTH, length]));
            }
            if let Some(hit) = on_menu {
                let normal = geometry::rotate(self.panel_pose.orientation, [0.0, 0.0, 1.0]);
                cursor_quad = Some(OverlayQuad::new(
                    CURSOR,
                    RigidPose {
                        position: geometry::add(hit.point, geometry::scale(normal, CURSOR_LIFT)),
                        orientation: self.panel_pose.orientation,
                    },
                    [CURSOR_SIZE; 2],
                ));
            }
        }

        // Active hand's thumbstick: flick sideways to step through non-active
        // drops, click to choose (plan §3.5). Pointing directly at a drop or
        // moving back onto the lens hands focus back to the laser.
        let stick = input.inputs[buttons.hand].filter(|_| input.focused);
        let flick = stick.map_or(0.0, |input| input.thumbstick[0]);
        let click = stick.is_some_and(|input| {
            input.buttons_pressed & touch_plus_buttons::THUMBSTICK_CLICK as u16 != 0
        });
        let on_lens = matches!(target, Target::Lens(_));
        if matches!(target, Target::Bubble(_)) || (on_lens && !self.last_rocio_on_lens) {
            self.stick_focus = None;
        }
        self.last_rocio_on_lens = on_lens;
        if flick.abs() < STICK_REARM {
            self.stick_armed = true;
        } else if self.stick_armed && flick.abs() > STICK_STEP {
            self.stick_armed = false;
            let active = self.rocio.active();
            let current = self.stick_focus.or(self.rocio.hovered()).unwrap_or(active);
            let step = if flick > 0.0 { 1 } else { Bubble::ALL.len() - 1 };
            let mut idx = (current.index() + step) % Bubble::ALL.len();
            if Bubble::ALL[idx] == active {
                idx = (idx + step) % Bubble::ALL.len();
            }
            self.stick_focus = Some(Bubble::ALL[idx]);
            output.haptics.push(pulse_hand(controller, 0.25, 6));
        }
        let pressed_stick = click && !self.stick_click;
        self.stick_click = click;

        let pressed = buttons.primary && !self.rocio_primary;
        self.rocio_primary = buttons.primary;
        let chosen = match target {
            Target::Lens(pixel) => {
                self.rocio.set_hovered(self.stick_focus, now);
                self.send_pointer(PointerInput {
                    position: Some(pixel),
                    primary: buttons.primary,
                    scroll: buttons.scroll,
                });
                self.stick_focus.filter(|_| pressed_stick)
            }
            Target::Bubble(bubble) => {
                self.rocio.set_hovered(Some(bubble), now);
                self.send_pointer(PointerInput {
                    position: None,
                    primary: buttons.primary,
                    scroll: 0.0,
                });
                pressed.then_some(bubble)
            }
            Target::Nothing => {
                self.rocio.set_hovered(self.stick_focus, now);
                self.send_pointer(PointerInput {
                    position: None,
                    primary: buttons.primary,
                    scroll: 0.0,
                });
                self.stick_focus.filter(|_| pressed_stick)
            }
        };
        if let Some(bubble) = chosen {
            if self.rocio.choose(bubble, now) {
                self.stick_focus = None;
                log::info!("SnailXR menu: drop {bubble:?} chosen");
            }
        }

        // The lens screen: hidden while the screens swap, then shown with
        // the lens bounce and the rise of the new screen. Composed BEFORE
        // BEAM and CURSOR so the laser dot always renders on top of the lens.
        let lens = self.rocio.lens(now);
        let wanted = if lens.visible {
            lens.screen
        } else {
            self.rocio.active()
        };
        if self.shown_bubble != Some(wanted) {
            self.renderer.select_bubble(wanted);
            self.shown_bubble = Some(wanted);
        }
        if lens.visible && self.atlas.is_some() {
            output.quads.push(OverlayQuad::new(
                PANEL,
                offset_pose(self.panel_pose, -rocio::LAYER_CENTER.x, lens.offset),
                PANEL_SIZE,
            ));
        }
        if let Some(beam) = beam_quad {
            output.quads.push(beam);
        }
        if let Some(cursor) = cursor_quad {
            output.quads.push(cursor);
        }

        // The liquid: every frame while something moves, every other frame
        // for the slow idle float (plan §2).
        let Some(atlas) = &self.atlas else {
            return;
        };
        self.goo_frames += 1;
        let settled = !self.rocio.animating(now) && !self.menu_theme.animating(now);
        let uniforms = match self.goo_uniforms {
            Some(uniforms)
                if settled
                    && !uniforms.has_wave()
                    && (self.rocio.reduce_motion() || self.goo_frames % 2 == 1) =>
            {
                uniforms
            }
            _ => {
                let scene = self.rocio.scene(self.menu_theme.current(), &atlas.layout, now);
                let lens = rocio::to_layer(Point::default());
                self.menu_theme.apply(scene, lens, now).uniforms()
            }
        };
        self.goo_uniforms = Some(uniforms);
        output.goo.push(GooQuad {
            layer: GOO_MENU,
            pose: self.panel_pose,
            size: rocio::GOO_SIZE_M,
            uniforms,
        });
    }

    fn release_desktop_buttons(&mut self) {
        if let Some(desktop) = &self.desktop {
            if self.desktop_left {
                desktop.push_pointer_button(PointerButtonId::Left, false);
            }
            if self.desktop_right {
                desktop.push_pointer_button(PointerButtonId::Right, false);
            }
            if self.desktop_middle {
                desktop.push_pointer_button(PointerButtonId::Middle, false);
            }
        }
        self.desktop_left = false;
        self.desktop_right = false;
        self.desktop_middle = false;
        self.click.reset();
        self.click_hand = None;
    }

    fn release_desktop_pointer(&mut self) {
        self.release_desktop_buttons();
        self.pointer.release();
    }

    fn sync_keyboard_visual(&mut self) {
        let visual = self.keyboard.visual_state();
        if self.last_keyboard_visual != Some(visual) {
            self.last_keyboard_visual = Some(visual);
            self.renderer.request_keyboard(visual);
        }
    }

    fn sync_keyboard_bubble_visual(&mut self, hovered: bool) {
        let visual = keyboard::KeyboardBubbleVisualState { hovered };
        if self.last_keyboard_bubble_visual != Some(visual) {
            self.last_keyboard_bubble_visual = Some(visual);
            self.renderer.request_keyboard_bubble(visual);
        }
    }

    fn release_keyboard(&mut self) {
        let events = self.keyboard.release_all();
        if let Some(desktop) = &self.desktop {
            for (key, pressed) in events {
                desktop.push_key_event(key, pressed);
            }
        }
        self.sync_keyboard_visual();
    }

    fn begin_hide_keyboard(&mut self) {
        self.release_keyboard();
        self.keyboard_presence.hide();
    }

    /// Processes one hand's interaction with the virtual keyboard. Returns
    /// `true` when the `Hide` key was triggered.
    fn step_keyboard(
        &mut self,
        hand: usize,
        pixel: Option<[f32; 2]>,
        trigger: bool,
        output: &mut OverlayFrameOutput,
    ) -> bool {
        let result = self.keyboard.update(hand, pixel, trigger);
        if let Some(desktop) = &self.desktop {
            for (key, pressed) in result.events {
                desktop.push_key_event(key, pressed);
            }
        }
        if result.key_pressed_haptic {
            let controller = if result.hand == LEFT {
                ControllerId::LEFT
            } else {
                ControllerId::RIGHT
            };
            output.haptics.push(pulse_hand(controller, 0.25, 15));
        }
        if result.hide_requested {
            self.begin_hide_keyboard();
            true
        } else {
            self.sync_keyboard_visual();
            false
        }
    }

    fn vr_desktop_default_size(&self) -> [f32; 2] {
        let width = VR_DESKTOP_DEFAULT_WIDTH;
        let default_aspect = 16.0_f32 / 9.0;
        let Some(desktop) = &self.desktop else {
            return [width, width / default_aspect];
        };
        let view = desktop.view();
        let monitor = view
            .showing
            .and_then(|id| view.monitors.iter().find(|m| m.id == id))
            .or_else(|| view.monitors.first());
        match monitor {
            Some(m) if m.width > 0 && m.height > 0 => {
                let aspect = (m.width as f32 / m.height as f32).clamp(0.5, 4.0);
                [width, width / aspect]
            }
            _ => [width, width / default_aspect],
        }
    }

    fn publish_vr_desktop(&mut self, reliable: bool) {
        let update = DesktopOverlayUpdate {
            visible: self.vr_desktop_open,
            // `0` follows whichever monitor is currently active on the server
            // (switchable from the Desktop tab via SourceSelect).
            source_id: 0,
            position: self.vr_desktop_pose.position,
            orientation: self.vr_desktop_pose.orientation,
            size: self.vr_desktop_size,
        };
        if !reliable
            && self
                .last_published_vr_overlay
                .is_some_and(|last| !overlay_changed_significantly(last, update))
        {
            return;
        }
        self.last_published_vr_overlay = Some(update);
        if let Some(desktop) = &self.desktop {
            desktop.publish_overlay(update, reliable);
        }
    }

    fn place_vr_desktop(&mut self, input: &OverlayFrameInput) {
        let head = input.head.unwrap_or(RigidPose::IDENTITY);
        // The Menu button, the watch's Monitor and Recenter share this placement:
        // where the user looks, also lying down (gaze recenter plan §2).
        let placed =
            geometry::place_in_gaze(head, VR_DESKTOP_DEFAULT_DISTANCE, VR_DESKTOP_DEFAULT_DROP);
        // Facing the eyes from below their line, as before.
        let orientation = geometry::screen_facing_head_with_roll(placed.position, head)
            .unwrap_or(placed.orientation);
        self.vr_desktop_pose = RigidPose {
            position: placed.position,
            orientation,
        };
        self.vr_desktop_size = self.vr_desktop_default_size();
        self.vr_desktop_generation = Some(input.reference_space_generation);
    }

    fn open_vr_desktop(&mut self, input: &OverlayFrameInput, output: &mut OverlayFrameOutput) {
        self.vr_desktop_open = true;
        self.vr_desktop_grab = None;
        self.vr_desktop_session_gen = self.desktop.as_ref().map(|d| d.session_generation());
        self.vr_was_aiming = [false; 2];
        self.vr_entry_blocked_mask = [0; 2];
        self.place_vr_desktop(input);
        self.publish_vr_desktop(true);
        output.haptics.push(pulse_hand(ControllerId::LEFT, 0.5, 40));
        log::info!("SnailXR in-VR desktop overlay opened");
    }

    fn close_vr_desktop(&mut self, output: &mut OverlayFrameOutput) {
        if !self.vr_desktop_open {
            return;
        }
        self.vr_desktop_open = false;
        self.vr_desktop_grab = None;
        self.vr_desktop_session_gen = None;
        self.vr_was_aiming = [false; 2];
        self.vr_entry_blocked_mask = [0; 2];
        self.hand_triggers = [TriggerLatch::default(); 2];
        self.keyboard_presence.snap_settled();
        self.sync_keyboard_bubble_visual(false);
        self.release_desktop_pointer();
        self.release_keyboard();
        self.aim_filter.reset();
        self.publish_vr_desktop(true);
        output.haptics.push(pulse_hand(ControllerId::LEFT, 0.25, 25));
        log::info!("SnailXR in-VR desktop overlay closed");
    }

    /// Native desktop layer (`DESKTOP_LAYER_V1`): while the PC streams the
    /// in-VR desktop on its own, keep a surface of its size and show it at
    /// the screen pose once the decoder rendered a frame into it.
    fn request_desktop_layer(&self, input: &OverlayFrameInput, output: &mut OverlayFrameOutput) {
        let Some(desktop) = &self.desktop else {
            return;
        };
        if !self.vr_desktop_open || input.desktop_shape.is_some() {
            return;
        }
        let layer = desktop.layer();
        if let Some((width, height)) = layer.wanted_surface() {
            output.surface_layer = Some(snail_openxr_client::SurfaceLayerRequest {
                width,
                height,
                pose: self.vr_desktop_pose,
                size: self.vr_desktop_size,
                visible: layer.showing(),
            });
        }
    }

    /// MB-2: ORs the synthetic space-drag bits into the left controller's
    /// pressed buttons. Only with `SPACE_DRAG_V1` negotiated (the tracking
    /// packet drops them otherwise).
    fn append_space_drag_bits(&mut self, now_ns: u64, output: &mut OverlayFrameOutput) {
        let bits = self.space_drag.bits(now_ns);
        if bits == 0 || !self.streamers.space_drag_session {
            return;
        }
        if let Some(left) = output.forwarded_inputs[LEFT].as_mut() {
            left.buttons_pressed |= bits;
        }
    }

    /// The VR brightness (brightness plan): the loop dims the projection
    /// and the desktop screens; the keyboard and its bubble are dimmed here.
    /// The menu, the watch, the lasers and their cursors keep full light.
    fn apply_brightness(&self, output: &mut OverlayFrameOutput) {
        let scale = self.brightness.color_scale();
        output.brightness = snail_openxr_client::ContentBrightness::new(scale);
        for quad in &mut output.quads {
            if matches!(quad.layer, KEYBOARD | KEYBOARD_BUBBLE) {
                quad.brightness = scale;
            }
        }
    }

    /// Emits `KEYBOARD` and/or `KEYBOARD_BUBBLE` quads according to `presence`
    /// before any beams/cursors are pushed so lasers always render on top.
    fn push_keyboard_and_bubble_quads(
        anchor: KeyboardAnchor,
        presence: PresenceFrame,
        output: &mut OverlayFrameOutput,
    ) {
        if let Some(k) = presence.keyboard {
            if k.opacity > 0.0 {
                let (pose, size) = anchor.rendered_keyboard(k);
                output
                    .quads
                    .push(OverlayQuad::new(KEYBOARD, pose, size).with_opacity(k.opacity));
            }
        }
        if let Some(b) = presence.bubble {
            if b.opacity > 0.0 {
                let (pose, diameter) = anchor.rendered_bubble(b);
                output.quads.push(
                    OverlayQuad::new(KEYBOARD_BUBBLE, pose, [diameter, diameter])
                        .with_opacity(b.opacity),
                );
            }
        }
    }

    /// Two-handed laser, cursor, `POINTER_V1`, `KEYBOARD_V1`, and keyboard-bubble
    /// routing while the menu is closed and a virtual desktop screen is visible
    /// (standalone or in-VR).
    #[allow(clippy::too_many_arguments)]
    fn point_desktop(
        &mut self,
        input: &OverlayFrameInput,
        anchor: Option<KeyboardAnchor>,
        presence: PresenceFrame,
        targets: [DesktopTarget; 2],
        dt: f32,
        now_s: f64,
        output: &mut OverlayFrameOutput,
        in_vr_overlay: bool,
    ) {
        let mut beams: [Option<OverlayQuad>; 2] = [None, None];
        let mut cursors: [Option<OverlayQuad>; 2] = [None, None];
        let eye = input.head.map_or([0.0; 3], |head| head.position);

        // 1. Per-hand trigger latches for independent keyboard & bubble input.
        let mut trigger_state = [(false, false); 2];
        for hand in [LEFT, RIGHT] {
            if input.focused && input.aim[hand].is_some() {
                let raw = input.inputs[hand].map_or(0.0, |c| c.trigger);
                trigger_state[hand] = self.hand_triggers[hand].update(raw);
            } else {
                self.hand_triggers[hand].reset();
            }
        }

        // 2. Collapsed keyboard bubble hover & tap (either hand can tap it).
        let bubble_hovered = presence.accepts_bubble_input
            && targets.iter().any(|t| matches!(t, DesktopTarget::Bubble(_)));
        self.keyboard_presence
            .set_bubble_hovered(bubble_hovered, now_s);
        if presence.accepts_bubble_input {
            self.sync_keyboard_bubble_visual(bubble_hovered);
        }
        let mut bubble_tapped = false;
        if let (Some(anchor), Some(bubble_tf)) = (anchor, presence.bubble) {
            if presence.accepts_bubble_input {
                let (bubble_pose, _) = anchor.rendered_bubble(bubble_tf);
                let bubble_normal = geometry::rotate(bubble_pose.orientation, [0.0, 0.0, 1.0]);
                for hand in [LEFT, RIGHT] {
                    if let DesktopTarget::Bubble(hit) = targets[hand] {
                        if let Some(aim) = input.aim[hand] {
                            if let Some((pose, length)) =
                                geometry::beam_pose(aim.position, hit.point, eye)
                            {
                                beams[hand] =
                                    Some(OverlayQuad::new(BEAM, pose, [BEAM_WIDTH, length]));
                            }
                            cursors[hand] = Some(OverlayQuad::new(
                                CURSOR,
                                RigidPose {
                                    position: geometry::add(
                                        hit.point,
                                        geometry::scale(bubble_normal, CURSOR_LIFT),
                                    ),
                                    orientation: bubble_pose.orientation,
                                },
                                [CURSOR_SIZE; 2],
                            ));
                        }
                        let entry_blocked = if in_vr_overlay {
                            self.vr_entry_blocked_mask[hand]
                        } else {
                            0
                        };
                        let (_, rising) = trigger_state[hand];
                        if !bubble_tapped && rising && (entry_blocked & ENTRY_MASK_TRIGGER == 0) {
                            bubble_tapped = true;
                            self.keyboard_presence.show(now_s);
                            let controller = if hand == LEFT {
                                ControllerId::LEFT
                            } else {
                                ControllerId::RIGHT
                            };
                            output.haptics.push(pulse_hand(controller, 0.25, 15));
                        }
                    }
                }
            }
        }

        // 3. Independent two-handed virtual keyboard input.
        if presence.accepts_keyboard_input {
            if let Some(anchor) = anchor {
                let kbd_normal = geometry::rotate(anchor.kbd_pose.orientation, [0.0, 0.0, 1.0]);
                let mut hide_triggered = false;
                for hand in [LEFT, RIGHT] {
                    let entry_blocked = if in_vr_overlay {
                        self.vr_entry_blocked_mask[hand]
                    } else {
                        0
                    };
                    let (pressed, _) = trigger_state[hand];
                    let trigger_now = pressed && (entry_blocked & ENTRY_MASK_TRIGGER == 0);
                    if let DesktopTarget::Keyboard { hit, pixel } = targets[hand] {
                        if let Some(aim) = input.aim[hand] {
                            if let Some((pose, length)) =
                                geometry::beam_pose(aim.position, hit.point, eye)
                            {
                                beams[hand] =
                                    Some(OverlayQuad::new(BEAM, pose, [BEAM_WIDTH, length]));
                            }
                            cursors[hand] = Some(OverlayQuad::new(
                                CURSOR,
                                RigidPose {
                                    position: geometry::add(
                                        hit.point,
                                        geometry::scale(kbd_normal, CURSOR_LIFT),
                                    ),
                                    orientation: anchor.kbd_pose.orientation,
                                },
                                [CURSOR_SIZE; 2],
                            ));
                        }
                        if !hide_triggered {
                            hide_triggered =
                                self.step_keyboard(hand, Some(pixel), trigger_now, output);
                        }
                    } else if !hide_triggered {
                        let tracked_trigger = if input.focused && input.aim[hand].is_some() {
                            trigger_now
                        } else {
                            false
                        };
                        self.step_keyboard(hand, None, tracked_trigger, output);
                    }
                }
            }
        }

        // 4. Single-cursor desktop mouse routing: a hand aiming at the keyboard
        //    or bubble never steals the mouse from the other hand, and an active
        //    click/drag locks mouse hand ownership until released.
        let on_kbd_or_bubble = [
            targets[LEFT].is_keyboard_or_bubble(),
            targets[RIGHT].is_keyboard_or_bubble(),
        ];
        let any_on_kbd_or_bubble = on_kbd_or_bubble[LEFT] || on_kbd_or_bubble[RIGHT];
        let mut click_engaged = self.desktop_left
            || self.desktop_right
            || self.desktop_middle
            || self.click.is_engaged();
        if click_engaged && on_kbd_or_bubble[self.pointer.hand()] {
            self.release_desktop_buttons();
            click_engaged = false;
        }
        let lock_mouse_hand = click_engaged && !on_kbd_or_bubble[self.pointer.hand()];
        let mouse_available = [LEFT, RIGHT].map(|hand| {
            if !input.focused || input.aim[hand].is_none() || on_kbd_or_bubble[hand] {
                return false;
            }
            if in_vr_overlay || any_on_kbd_or_bubble {
                matches!(targets[hand], DesktopTarget::Screen(_))
                    || (click_engaged && hand == self.pointer.hand())
            } else {
                true
            }
        });
        let any_mouse_available = mouse_available[LEFT] || mouse_available[RIGHT];

        if any_mouse_available {
            let buttons =
                self.pointer
                    .update_with_lock(input.inputs, mouse_available, dt, lock_mouse_hand);
            let mouse_hand = buttons.hand;
            let entry_blocked = if in_vr_overlay {
                self.vr_entry_blocked_mask[mouse_hand]
            } else {
                0
            };
            if let Some(aim) = input.aim[mouse_hand]
                .filter(|_| input.focused && !on_kbd_or_bubble[mouse_hand])
            {
                let hit = match targets[mouse_hand] {
                    DesktopTarget::Screen(h) => Some(h),
                    _ => None,
                };
                if in_vr_overlay && hit.is_none() && !click_engaged {
                    self.release_desktop_pointer();
                } else {
                    let direction = geometry::rotate(aim.orientation, [0.0, 0.0, -1.0]);
                    // Freeze the cursor while a click is made; holding drags.
                    if self.click_hand != Some(mouse_hand) {
                        self.click.reset();
                        self.click_hand = Some(mouse_hand);
                    }
                    let anchored = self.click.has_anchor();
                    let ctrl = input.inputs[mouse_hand];
                    let trigger_entry_ok = entry_blocked & ENTRY_MASK_TRIGGER == 0;
                    let trigger_allowed = trigger_entry_ok && !self.pointer.waiting_for_release();
                    let left_now = buttons.primary
                        && trigger_entry_ok
                        && (hit.is_some() || self.desktop_left || anchored);
                    // In VR overlay mode, grip is reserved exclusively for moving the screen;
                    // right-click stays on A / X.
                    let right_raw = ctrl.is_some_and(|c| {
                        (!in_vr_overlay && c.grip >= 0.6)
                            || (c.buttons_pressed
                                & (touch_plus_buttons::A | touch_plus_buttons::X) as u16
                                != 0)
                    });
                    let right_now = right_raw
                        && (entry_blocked & ENTRY_MASK_RIGHT_CLICK == 0)
                        && (hit.is_some() || self.desktop_right || anchored);
                    let middle_raw = ctrl.is_some_and(|c| {
                        c.buttons_pressed & touch_plus_buttons::THUMBSTICK_CLICK as u16 != 0
                    });
                    let middle_now = middle_raw
                        && (entry_blocked & ENTRY_MASK_MIDDLE_CLICK == 0)
                        && (hit.is_some() || self.desktop_middle || anchored);

                    let click = self.click.update(ClickInput {
                        now_s,
                        direction,
                        hit: hit.map(CursorPoint::from),
                        trigger: ctrl.map_or(0.0, |c| c.trigger),
                        trigger_allowed,
                        want: [left_now, right_now, middle_now],
                        held: [self.desktop_left, self.desktop_right, self.desktop_middle],
                    });
                    if click.drag_started {
                        let controller = if mouse_hand == LEFT {
                            ControllerId::LEFT
                        } else {
                            ControllerId::RIGHT
                        };
                        output.haptics.push(pulse_hand(controller, 0.1, 10));
                    }

                    if !in_vr_overlay || click.cursor.is_some() {
                        let tip = click.cursor.map(|c| c.point).unwrap_or_else(|| {
                            geometry::add(aim.position, geometry::scale(direction, BEAM_IDLE_LENGTH))
                        });
                        if let Some((pose, length)) = geometry::beam_pose(aim.position, tip, eye) {
                            beams[mouse_hand] =
                                Some(OverlayQuad::new(BEAM, pose, [BEAM_WIDTH, length]));
                        }
                    }
                    if let Some(c) = click.cursor {
                        cursors[mouse_hand] = Some(OverlayQuad::new(
                            CURSOR,
                            RigidPose {
                                position: geometry::add(
                                    c.point,
                                    geometry::scale(c.normal, CURSOR_LIFT),
                                ),
                                orientation: c.orientation,
                            },
                            [CURSOR_SIZE; 2],
                        ));
                    }

                    let [left_now, right_now, middle_now] = click.buttons;
                    if let Some(desktop) = &self.desktop {
                        if let Some([u, v]) = click.motion {
                            desktop.push_pointer_motion(u, v);
                        }
                        if left_now != self.desktop_left {
                            desktop.push_pointer_button(PointerButtonId::Left, left_now);
                        }
                        if right_now != self.desktop_right {
                            desktop.push_pointer_button(PointerButtonId::Right, right_now);
                        }
                        if middle_now != self.desktop_middle {
                            desktop.push_pointer_button(PointerButtonId::Middle, middle_now);
                        }
                        if hit.is_some() {
                            let stick_x = ctrl.map_or(0.0, |c| c.thumbstick[0]);
                            let defl_x = ((stick_x.abs() - 0.25) / 0.75).max(0.0);
                            let dt_clamped = if dt.is_finite() {
                                dt.clamp(0.0, 0.1)
                            } else {
                                0.0
                            };
                            let dx = stick_x.signum() * defl_x * 6.0 * dt_clamped;
                            let dy = buttons.scroll;
                            if dx.abs() > 1e-4 || dy.abs() > 1e-4 {
                                desktop.push_pointer_scroll(dx, dy);
                            }
                        }
                    }
                    self.desktop_left = left_now;
                    self.desktop_right = right_now;
                    self.desktop_middle = middle_now;
                }
            } else {
                self.release_desktop_buttons();
            }
        } else {
            self.release_desktop_buttons();
        }

        // 5. Emit beams before cursors. Right hand (or sole hand) uses BEAM/CURSOR;
        //    left hand uses BEAM_2/CURSOR_2 whenever both hands are visible.
        let both_beams = beams[LEFT].is_some() && beams[RIGHT].is_some();
        if let Some(mut beam) = beams[RIGHT] {
            beam.layer = BEAM;
            output.quads.push(beam);
        }
        if let Some(mut beam) = beams[LEFT] {
            beam.layer = if both_beams { BEAM_2 } else { BEAM };
            output.quads.push(beam);
        }
        let both_cursors = cursors[LEFT].is_some() && cursors[RIGHT].is_some();
        if let Some(mut cursor) = cursors[RIGHT] {
            cursor.layer = CURSOR;
            output.quads.push(cursor);
        }
        if let Some(mut cursor) = cursors[LEFT] {
            cursor.layer = if both_cursors { CURSOR_2 } else { CURSOR };
            output.quads.push(cursor);
        }
    }

    fn send_pointer(&mut self, input: PointerInput) {
        if self.last_pointer != Some(input) || input.scroll != 0.0 {
            self.renderer.send_pointer(input);
            self.last_pointer = Some(input);
        }
    }

    /// Progress ring above the right controller while B is being held.
    fn ring(&mut self, input: &OverlayFrameInput, fill: f32, output: &mut OverlayFrameOutput) {
        let step = ((fill.clamp(0.0, 1.0) * f32::from(RING_STEPS)) as u16).min(RING_STEPS);
        if self.requested_ring != Some(step) {
            self.renderer.request_ring(Some(step));
            self.requested_ring = Some(step);
        }
        let ready = self
            .renderer
            .ring_image()
            .is_some_and(|(painted, _)| painted.abs_diff(step) <= 2);
        let (Some(aim), Some(head)) = (input.aim[RIGHT], input.head) else {
            return;
        };
        let center = geometry::add(aim.position, [0.0, RING_LIFT, 0.0]);
        if let (true, Some(pose)) = (ready, geometry::billboard(center, head.position)) {
            output
                .quads
                .push(OverlayQuad::new(RING, pose, [RING_DIAMETER; 2]));
        }
    }
}

impl MenuOverlay {
    /// Tells the menu thread about refresh-rate changes and applies the
    /// saved rate once the runtime has listed the supported ones.
    fn follow_refresh(&mut self, refresh: DisplayRefresh, output: &mut OverlayFrameOutput) {
        if self.reported_refresh != Some(refresh) {
            self.reported_refresh = Some(refresh);
            self.renderer.set_display_refresh(refresh);
            if refresh.current_hz.is_finite() && refresh.current_hz >= 45.0 {
                let millihz = (refresh.current_hz * 1_000.0).round() as u32;
                if let Some(video) = &self.video {
                    video.set_headset_refresh_millihz(millihz);
                }
            }
        }
        if refresh.supported().is_empty() {
            return;
        }
        if let Some(saved) = self.startup_refresh.take() {
            match refresh.matching(saved) {
                Some(rate) if output.request_refresh_hz.is_none() => {
                    output.request_refresh_hz = Some(rate);
                }
                Some(_) => {}
                None => log::warn!(
                    "SnailXR menu: saved refresh rate {saved} Hz is not supported ({:?})",
                    refresh.supported()
                ),
            }
        }
    }
}

/// Starts the thread painting the watch face; `None` (logged) if it cannot.
fn spawn_watch_face(
    appearance: Appearance,
    clock: crate::settings::ClockFormat,
    battery: Option<BatterySource>,
) -> Option<WatchFaceThread> {
    WatchFaceThread::spawn(appearance, clock, battery)
        .map_err(|error| log::error!("SnailXR watch unavailable: {error}"))
        .ok()
}

/// Display time in seconds, the clock of `snail_ui::motion`.
fn seconds(input: &OverlayFrameInput) -> f64 {
    input.display_time.as_nanos() as f64 * 1e-9
}

/// `pose` moved `right` metres along its +X and `down` metres along its -Y.
fn offset_pose(pose: RigidPose, right: f32, down: f32) -> RigidPose {
    RigidPose {
        position: geometry::add(
            pose.position,
            geometry::rotate(pose.orientation, [right, -down, 0.0]),
        ),
        orientation: pose.orientation,
    }
}

fn pulse(amplitude: f32, milliseconds: u64) -> HapticPulse {
    pulse_hand(ControllerId::RIGHT, amplitude, milliseconds)
}

/// The Streamers settings (29–36) of a snapshot, when the PC lists them.
fn streamers_values(snapshot: &crate::remote_settings::RemoteSnapshot) -> Option<StreamersValues> {
    use snail_protocol::{SettingId, SettingValue};
    let bool_of = |id| match snapshot.get(id)?.value {
        SettingValue::Bool(value) => Some(value),
        _ => None,
    };
    let enum_of = |id| match snapshot.get(id)?.value {
        SettingValue::Enum(value) => Some(value),
        _ => None,
    };
    Some(StreamersValues {
        clips: bool_of(SettingId::CLIPS_ENABLED)?,
        seconds: enum_of(SettingId::CLIP_SECONDS)?,
        quality: enum_of(SettingId::CLIP_QUALITY)?,
        codec: enum_of(SettingId::CLIP_CODEC)?,
        mic: bool_of(SettingId::CLIP_MIC)?,
        mirror: bool_of(SettingId::MIRROR_ENABLED)?,
        resolution: enum_of(SettingId::SPECTATOR_RESOLUTION)?,
        view: enum_of(SettingId::SPECTATOR_VIEW)?,
    })
}

fn streamers_control_enabled(
    control: Control,
    values: StreamersValues,
    codecs: u8,
    space_drag_session: bool,
) -> bool {
    match control {
        Control::SpaceDrag => space_drag_session,
        Control::Save => values.clips,
        Control::Codec(index) => codecs & (1 << index) != 0,
        _ => true,
    }
}

/// What a press on `control` changes.
fn streamers_press(
    ui: &mut StreamersUi,
    hand: usize,
    control: streamers_face::ControlHit,
    values: StreamersValues,
    now: f64,
    changes: &mut Vec<snail_protocol::SettingEntry>,
) {
    use snail_protocol::{SettingEntry, SettingId, SettingValue};
    let mut next = values;
    let mut set = |id, value| changes.push(SettingEntry { id, value });
    match control.control {
        Control::Fold => {
            ui.bubble.set_open(false, now);
            ui.help = false;
            return;
        }
        Control::Help => {
            ui.help = !ui.help;
            return;
        }
        Control::SpaceDrag => {
            ui.space_drag = !ui.space_drag;
            ui.space_drag_changed = Some(ui.space_drag);
            return;
        }
        Control::Save => {
            if !values.clips {
                return;
            }
            if let Some(remote) = &ui.remote {
                match remote.request_clip_save() {
                    Ok(request) => {
                        ui.save_request = Some(request);
                        ui.save = SaveView::Saving;
                        ui.save_done_at = None;
                    }
                    Err(crate::remote_settings::UpdateRefused::Busy)
                        if ui.save_request.is_some() =>
                    {
                        ui.save = SaveView::Saving;
                        ui.save_done_at = None;
                    }
                    Err(_) => {
                        ui.save = SaveView::Busy;
                        ui.save_done_at = Some(now);
                    }
                }
            }
            return;
        }
        Control::ClipsToggle => {
            next.clips = !values.clips;
            set(SettingId::CLIPS_ENABLED, SettingValue::Bool(next.clips));
        }
        Control::Length => {
            if let Some(stop) = control.stop {
                next.seconds = stop;
                ui.dragging = Some((hand, stop));
            }
        }
        Control::Quality(index) => {
            next.quality = index;
            set(SettingId::CLIP_QUALITY, SettingValue::Enum(index));
        }
        Control::Codec(index) => {
            if ui.codecs & (1 << index) == 0 {
                return;
            }
            next.codec = index;
            set(SettingId::CLIP_CODEC, SettingValue::Enum(index));
        }
        Control::Mic => {
            next.mic = !values.mic;
            set(SettingId::CLIP_MIC, SettingValue::Bool(next.mic));
        }
        Control::MirrorToggle => {
            next.mirror = !values.mirror;
            set(SettingId::MIRROR_ENABLED, SettingValue::Bool(next.mirror));
        }
        Control::Resolution(index) => {
            next.resolution = index;
            set(SettingId::SPECTATOR_RESOLUTION, SettingValue::Enum(index));
        }
        Control::View(index) => {
            next.view = index;
            set(SettingId::SPECTATOR_VIEW, SettingValue::Enum(index));
        }
    }
    if next != values {
        ui.local = Some(next);
        if next.clips != values.clips {
            ui.save = SaveView::Idle;
            ui.save_done_at = None;
        }
    }
}

fn pulse_hand(controller_id: ControllerId, amplitude: f32, milliseconds: u64) -> HapticPulse {
    HapticPulse {
        controller_id,
        duration_ns: milliseconds * 1_000_000,
        frequency_hz: 0.0,
        amplitude,
    }
}

fn overlay_changed_significantly(a: DesktopOverlayUpdate, b: DesktopOverlayUpdate) -> bool {
    const EPS: f32 = 5e-4;
    a.visible != b.visible
        || a.source_id != b.source_id
        || (0..3).any(|i| (a.position[i] - b.position[i]).abs() > EPS)
        || (0..4).any(|i| (a.orientation[i] - b.orientation[i]).abs() > EPS)
        || (0..2).any(|i| (a.size[i] - b.size[i]).abs() > EPS)
}

fn classify_desktop_targets(
    input: &OverlayFrameInput,
    shape: DesktopShape,
    kbd_hit_quad: Option<(RigidPose, [f32; 2])>,
    bubble_hit_disc: Option<(RigidPose, f32)>,
) -> [DesktopTarget; 2] {
    if !input.focused {
        return [DesktopTarget::Nothing; 2];
    }
    [LEFT, RIGHT].map(|hand| {
        let Some(aim) = input.aim[hand] else {
            return DesktopTarget::Nothing;
        };
        let dir = geometry::rotate(aim.orientation, [0.0, 0.0, -1.0]);
        if let Some((b_pose, b_diameter)) = bubble_hit_disc {
            if let Some(hit) = geometry::ray_hit_disc(aim.position, dir, b_pose, b_diameter) {
                return DesktopTarget::Bubble(hit);
            }
        }
        if let Some((k_pose, k_size)) = kbd_hit_quad {
            if let Some(hit) =
                geometry::ray_hit_quad(aim.position, dir, k_pose, k_size).filter(|h| h.inside)
            {
                let pixel = geometry::local_to_pixel(
                    hit.local,
                    k_size,
                    [keyboard::KEYBOARD_WIDTH, keyboard::KEYBOARD_HEIGHT],
                );
                return DesktopTarget::Keyboard { hit, pixel };
            }
        }
        if let Some(hit) = geometry::ray_hit_desktop(aim.position, dir, shape) {
            return DesktopTarget::Screen(hit);
        }
        DesktopTarget::Nothing
    })
}

fn entry_button_mask(ctrl: Option<snail_core::ControllerInputSnapshot>) -> u8 {
    let Some(c) = ctrl else {
        return 0;
    };
    let mut mask = 0;
    if c.trigger >= 0.5 {
        mask |= ENTRY_MASK_TRIGGER;
    }
    if c.buttons_pressed & (touch_plus_buttons::A | touch_plus_buttons::X) as u16 != 0 {
        mask |= ENTRY_MASK_RIGHT_CLICK;
    }
    if c.buttons_pressed & touch_plus_buttons::THUMBSTICK_CLICK as u16 != 0 {
        mask |= ENTRY_MASK_MIDDLE_CLICK;
    }
    mask
}

impl OverlayClient for MenuOverlay {
    fn layer_specs(&self) -> Vec<OverlayLayerSpec> {
        let spec = |width, height| OverlayLayerSpec { width, height };
        vec![
            spec(render::PANEL_WIDTH, render::PANEL_HEIGHT),
            spec(BEAM_PIXELS[0], BEAM_PIXELS[1]),
            spec(CURSOR_PIXELS, CURSOR_PIXELS),
            spec(RING_SIZE, RING_SIZE),
            spec(keyboard::KEYBOARD_WIDTH, keyboard::KEYBOARD_HEIGHT),
            spec(
                keyboard::KEYBOARD_BUBBLE_SIZE,
                keyboard::KEYBOARD_BUBBLE_SIZE,
            ),
            spec(BEAM_PIXELS[0], BEAM_PIXELS[1]),
            spec(CURSOR_PIXELS, CURSOR_PIXELS),
        ]
    }

    fn goo_layer_specs(&self) -> Vec<GooLayerSpec> {
        let (width, height) = rocio::GOO_SIZE_PX;
        let (atlas_width, atlas_height) = rocio::ATLAS_SIZE;
        let (watch_width, watch_height) = watch::WATCH_SIZE_PX;
        let (watch_atlas_width, watch_atlas_height) = watch_face::ATLAS_SIZE;
        let mut specs = vec![
            GooLayerSpec {
                width,
                height,
                atlas_width,
                atlas_height,
            },
            GooLayerSpec {
                width: watch_width,
                height: watch_height,
                atlas_width: watch_atlas_width,
                atlas_height: watch_atlas_height,
            },
        ];
        let (streamers_width, streamers_height) = streamers::LAYER_SIZE_PX;
        specs.push(GooLayerSpec {
            width: streamers_width,
            height: streamers_height,
            atlas_width: streamers_face::ATLAS_SIZE.0,
            atlas_height: streamers_face::ATLAS_SIZE.1,
        });
        if self.goo_demo.is_some() {
            specs.push(goo_demo::GooDemo::spec());
        }
        specs
    }

    fn latest_goo_atlas(
        &mut self,
        layer: usize,
        uploaded_revision: u64,
    ) -> Option<Arc<OverlayImage>> {
        match layer {
            GOO_MENU => self
                .atlas
                .as_ref()
                .map(|atlas| atlas.image.clone())
                .filter(|image| image.revision > uploaded_revision),
            GOO_WATCH => self
                .watch_atlas
                .as_ref()
                .map(|atlas| atlas.image.clone())
                .filter(|image| image.revision > uploaded_revision),
            GOO_STREAMERS => self
                .streamers
                .atlas
                .as_ref()
                .map(|atlas| atlas.image.clone())
                .filter(|image| image.revision > uploaded_revision),
            GOO_DEMO => self
                .goo_demo
                .as_mut()
                .and_then(|demo| demo.latest_atlas(uploaded_revision)),
            _ => None,
        }
    }

    fn frame(&mut self, input: &OverlayFrameInput, output: &mut OverlayFrameOutput) {
        let now = input.display_time.as_nanos();
        let dt = self
            .last_time_ns
            .map_or(0.0, |last| now.saturating_sub(last) as f32 * 1e-9);
        self.last_time_ns = Some(now);
        if let Some(demo) = &mut self.goo_demo {
            demo.frame(input, GOO_DEMO, output);
        }
        if self.rocio_layout != Some(input.goo_available) {
            self.rocio_layout = Some(input.goo_available);
            self.renderer.set_rocio(input.goo_available);
            log::info!(
                "SnailXR menu layout: {}",
                if input.goo_available { "Rocío" } else { "panel (no «Gota» layer)" }
            );
        }

        let grip_pressed =
            [LEFT, RIGHT].map(|hand| input.focused && input.inputs[hand].is_some_and(|c| c.grip >= GRAB_PRESS));

        let mut toggle_vr_desktop_requested = false;
        let mut toggle_keyboard_requested = false;
        while let Some(event) = self.renderer.try_event() {
            match event {
                MenuEvent::Close => self.close(output),
                MenuEvent::HoldChanged(hold) => {
                    self.timing = HoldTiming::with_threshold(hold.nanos());
                }
                MenuEvent::RefreshRate(hz) => output.request_refresh_hz = Some(hz),
                MenuEvent::DesktopLayout(layout) => self.desktop_layout = layout,
                MenuEvent::DesktopRecenter => {
                    output.desktop_recenter = true;
                    if self.open {
                        self.place_panel(input);
                    }
                    if self.vr_desktop_open {
                        self.place_vr_desktop(input);
                        self.publish_vr_desktop(true);
                    }
                }
                MenuEvent::ToggleVrDesktop => toggle_vr_desktop_requested = true,
                MenuEvent::ToggleKeyboard => toggle_keyboard_requested = true,
                MenuEvent::Appearance(appearance) => {
                    self.appearance = appearance;
                    self.requested_ring = None;
                    if let Some(face) = &self.watch_face {
                        face.set_style(appearance, self.watch.config().clock);
                    }
                }
                MenuEvent::Watch(settings) => self.set_watch(settings),
                MenuEvent::ReduceMotion(on) => {
                    self.rocio.set_reduce_motion(on);
                    self.streamers.bubble.set_reduce_motion(on);
                    self.streamers.uniforms = None;
                    self.keyboard_presence.set_reduce_motion(on);
                    self.goo_uniforms = None;
                }
                MenuEvent::Brightness(brightness) => self.brightness = brightness,
            }
        }
        output.desktop_layout = self.desktop_layout;
        self.follow_refresh(input.display_refresh, output);

        let right = input.inputs[RIGHT].filter(|_| input.focused);
        let gesture = match right {
            Some(right) => {
                let b = right.buttons_pressed & touch_plus_buttons::B as u16 != 0;
                self.hold.update(now, b, self.timing)
            }
            None => {
                self.hold.reset();
                hold::HoldUpdate::default()
            }
        };
        if self.open_at_start && input.focused && input.head.is_some() {
            self.open_at_start = false;
            if !self.open {
                self.open(input, output);
            }
        }
        if gesture.fired {
            if self.open {
                self.close(output);
            } else {
                self.open(input, output);
            }
        } else if gesture.short_press {
            self.close(output);
        }

        // The watch takes the laser first; while it is claimed (or Monitor was
        // just pressed), suppress both hands for menu/desktop pointing so the
        // watch-wearing hand does not shoot a second laser into the menu or
        // newly opened desktop.
        let now_s = seconds(input);
        let raw = input;
        let watch = self.frame_watch(raw, output);
        if watch.clip {
            self.save_clip_from_watch(now_s);
        }
        let overlay_supported = self
            .desktop
            .as_ref()
            .is_none_or(|desktop| desktop.overlay_available());
        if watch.monitor {
            self.press_monitor(raw, overlay_supported, output);
        }
        if self.open && self.panel_generation != Some(raw.reference_space_generation) {
            self.place_panel(raw);
        }
        let streamers = self.frame_streamers(raw, watch.claimed.is_none() && !watch.monitor, output);
        let pointing = (watch.claimed.is_some() || watch.monitor || streamers.claimed.is_some())
            .then(|| {
            let mut pointing = *raw;
            pointing.aim = [None; 2];
            pointing.inputs = [None; 2];
            pointing
        });
        let input = pointing.as_ref().unwrap_or(raw);

        // Close the in-VR desktop overlay automatically if the session ended,
        // reconnected between frames, or switched into standalone desktop mode.
        let current_session_gen = self.desktop.as_ref().map(|desktop| desktop.session_generation());
        let session_changed = self.vr_desktop_session_gen.is_some()
            && self.vr_desktop_session_gen != current_session_gen;
        if self.vr_desktop_open
            && (!overlay_supported || input.desktop_shape.is_some() || session_changed)
        {
            self.vr_desktop_open = false;
            self.vr_desktop_grab = None;
            self.vr_desktop_session_gen = None;
            self.vr_was_aiming = [false; 2];
            self.vr_entry_blocked_mask = [0; 2];
            self.release_desktop_pointer();
            self.release_keyboard();
            self.aim_filter.reset();
            if !session_changed {
                self.publish_vr_desktop(true);
            } else {
                self.last_published_vr_overlay = None;
            }
        }

        let is_standalone_desktop = input.desktop_shape.is_some();
        if self.was_standalone_desktop && !is_standalone_desktop {
            // Transitioning from the initial standalone desktop screen into VR
            // (e.g. VRChat): ensure the keyboard is visible together with the
            // in-VR desktop screen even if it was hidden earlier.
            self.keyboard_presence.show_immediate();
        }
        self.was_standalone_desktop = is_standalone_desktop;

        if let Some(on) = self.streamers.space_drag_changed.take() {
            self.renderer.set_space_drag(on);
        }
        let drag_on = self.streamers.space_drag && self.streamers.space_drag_session;
        let menu_owned = overlay_supported || drag_on;
        // Menu (≡) belongs to SnailXR while the overlay exists or space drag
        // is on: the game never sees it (VRChat would get ApplicationMenu).
        self.gate
            .set_hidden_buttons(if menu_owned { MENU } else { 0 });
        let left_menu_held = raw.inputs[LEFT].is_some_and(|left| left.buttons_pressed & MENU != 0);
        self.menu_button.set_drag_enabled(drag_on, left_menu_held);
        if !self.streamers.space_drag_session {
            self.space_drag.clear();
        } else if self.space_drag_was_on && !drag_on {
            // Switched off: the PC puts the world back.
            self.space_drag.release();
            self.space_drag.request_reset(now);
        }
        self.space_drag_was_on = drag_on;
        let menu_tapped = if self.open || input.desktop_shape.is_some() || !menu_owned {
            self.menu_button.reset(left_menu_held);
            self.space_drag.release();
            false
        } else {
            match raw.inputs[LEFT].filter(|_| input.focused) {
                Some(left) => {
                    let pressed = left.buttons_pressed & MENU != 0;
                    let events = self.menu_button.update(now, pressed);
                    self.space_drag.feed(now, &events);
                    events
                        .into_iter()
                        .flatten()
                        .any(|event| event == MenuButtonEvent::Tap)
                }
                None => {
                    self.menu_button.reset(false);
                    self.space_drag.release();
                    false
                }
            }
        };

        if (menu_tapped || toggle_vr_desktop_requested)
            && !self.open
            && input.desktop_shape.is_none()
            && overlay_supported
        {
            if self.vr_desktop_open {
                self.close_vr_desktop(output);
            } else {
                self.open_vr_desktop(input, output);
            }
        }

        let dt_clamped = if dt.is_finite() {
            dt.clamp(0.0, 0.1)
        } else {
            0.0
        };

        if toggle_keyboard_requested {
            if !self.open
                && input.desktop_shape.is_none()
                && !self.vr_desktop_open
                && overlay_supported
            {
                // Inside VRChat with the screen closed: open both screen and
                // keyboard together immediately (no animation).
                self.keyboard_presence.show_immediate();
                self.open_vr_desktop(input, output);
            } else if !self.keyboard_presence.toggle(now_s) {
                self.release_keyboard();
            }
        }

        let keyboard_supported = self
            .desktop
            .as_ref()
            .is_none_or(|desktop| desktop.keyboard_available());
        let empty_presence = PresenceFrame {
            keyboard: None,
            bubble: None,
            accepts_keyboard_input: false,
            accepts_bubble_input: false,
        };
        if self.open {
            if self.vr_desktop_grab.take().is_some() {
                self.publish_vr_desktop(true);
            }
            self.vr_was_aiming = [false; 2];
            self.vr_entry_blocked_mask = [0; 2];
            self.hand_triggers = [TriggerLatch::default(); 2];
            self.keyboard_presence.set_bubble_hovered(false, now_s);
            self.sync_keyboard_bubble_visual(false);
            self.release_desktop_buttons();
            self.release_keyboard();
            self.aim_filter.reset();
            output.forwarded_inputs = self.gate.forward(raw.inputs, true);
            if self.panel_generation != Some(input.reference_space_generation) {
                self.place_panel(input);
            }
            if input.goo_available {
                self.frame_rocio(input, dt, output);
            } else {
                output
                    .quads
                    .push(OverlayQuad::new(PANEL, self.panel_pose, PANEL_SIZE));
                self.point(input, dt, output);
            }
            if let Some(beam) = streamers.beam {
                output.quads.push(beam);
            }
            if let Some(cursor) = streamers.cursor {
                output.quads.push(cursor);
            }
        } else if let Some(shape) = input.desktop_shape {
            // Every desktop laser (mouse, keyboard, bubble) uses the smoothed ray.
            let smoothed = self.aim_filter.smooth(input);
            let input = &smoothed;
            output.forwarded_inputs = self.gate.forward_gated(raw.inputs, watch.gates());
            let (anchor, presence) = if keyboard_supported {
                let presence =
                    self.keyboard_presence
                        .step(dt_clamped, now_s, input.opacity_available);
                let anchor = KeyboardAnchor::below_desktop(shape);
                Self::push_keyboard_and_bubble_quads(anchor, presence, output);
                (Some(anchor), presence)
            } else {
                (None, empty_presence)
            };
            if !presence.accepts_keyboard_input {
                self.release_keyboard();
            }
            let kbd_hit = anchor
                .filter(|_| presence.accepts_keyboard_input)
                .map(|a| (a.kbd_pose, a.kbd_size));
            let bubble_hit = anchor
                .filter(|_| presence.accepts_bubble_input)
                .and_then(|a| presence.bubble.map(|b| a.rendered_bubble(b)));
            let targets = classify_desktop_targets(input, shape, kbd_hit, bubble_hit);
            self.point_desktop(
                input, anchor, presence, targets, dt, now_s, output, false,
            );
        } else if self.vr_desktop_open {
            // Every desktop laser (mouse, keyboard, bubble, screen grab) uses the
            // smoothed ray.
            let smoothed = self.aim_filter.smooth(input);
            let input = &smoothed;
            if self.vr_desktop_generation != Some(input.reference_space_generation) {
                self.place_vr_desktop(input);
                self.publish_vr_desktop(true);
            }
            let presence = if keyboard_supported {
                self.keyboard_presence
                    .step(dt_clamped, now_s, input.opacity_available)
            } else {
                empty_presence
            };
            // Raycast both hands once against bubble -> keyboard -> screen so
            // grab, VRChat input blocking, entry masking, and two-handed routing
            // all agree on the exact same hits.
            let initial_shape = DesktopShape::Quad {
                pose: self.vr_desktop_pose,
                size: self.vr_desktop_size,
            };
            let initial_anchor = keyboard_supported
                .then(|| KeyboardAnchor::below_quad(self.vr_desktop_pose, self.vr_desktop_size));
            let initial_kbd_hit = initial_anchor
                .filter(|_| presence.accepts_keyboard_input)
                .map(|a| (a.kbd_pose, a.kbd_size));
            let initial_bubble_hit = initial_anchor
                .filter(|_| presence.accepts_bubble_input)
                .and_then(|a| presence.bubble.map(|b| a.rendered_bubble(b)));
            let targets =
                classify_desktop_targets(input, initial_shape, initial_kbd_hit, initial_bubble_hit);

            // Update Grab state (rising-edge grip while aiming at screen, keyboard
            // or bubble; release below GRAB_RELEASE). Defer beam emission until
            // after KEYBOARD / KEYBOARD_BUBBLE are pushed so the beam stays on top.
            let mut grab_beam: Option<OverlayQuad> = None;
            if let Some(mut grab) = self.vr_desktop_grab {
                let grip = input.inputs[grab.hand].map_or(0.0, |c| c.grip);
                let aim = input.aim[grab.hand].filter(|_| input.focused);
                if grip < GRAB_RELEASE || aim.is_none() {
                    self.vr_desktop_grab = None;
                    self.publish_vr_desktop(true);
                } else if let Some(aim) = aim {
                    if let Some(ctrl) = input.inputs[grab.hand] {
                        let stick_y = ctrl.thumbstick[1];
                        let defl_y = ((stick_y.abs() - 0.25) / 0.75).max(0.0);
                        if defl_y > 0.0 {
                            grab.distance = (grab.distance
                                + stick_y.signum() * defl_y * GRAB_DISTANCE_SPEED * dt_clamped)
                                .clamp(VR_DESKTOP_MIN_DIST, VR_DESKTOP_MAX_DIST);
                        }
                        let stick_x = ctrl.thumbstick[0];
                        let defl_x = ((stick_x.abs() - 0.25) / 0.75).max(0.0);
                        if defl_x > 0.0
                            && self.vr_desktop_size[0] > 1e-3
                            && self.vr_desktop_size[1] > 1e-3
                        {
                            let old_w = self.vr_desktop_size[0];
                            let aspect = old_w / self.vr_desktop_size[1];
                            let new_w = (old_w
                                + stick_x.signum() * defl_x * GRAB_RESIZE_SPEED * dt_clamped)
                                .clamp(VR_DESKTOP_MIN_WIDTH, VR_DESKTOP_MAX_WIDTH);
                            let scale = new_w / old_w;
                            self.vr_desktop_size = [new_w, new_w / aspect];
                            for component in &mut grab.local_offset {
                                *component *= scale;
                            }
                        }
                    }
                    let dir = geometry::rotate(aim.orientation, [0.0, 0.0, -1.0]);
                    let target_hit =
                        geometry::add(aim.position, geometry::scale(dir, grab.distance));
                    let head = input.head.unwrap_or(RigidPose::IDENTITY);
                    let orient_est =
                        geometry::screen_facing_head_with_roll(self.vr_desktop_pose.position, head)
                            .unwrap_or(self.vr_desktop_pose.orientation);
                    let offset_world = geometry::rotate(orient_est, grab.local_offset);
                    let mut new_pos = geometry::sub(target_hit, offset_world);
                    // Prevent dragging the screen directly through the viewer's head.
                    let from_head = geometry::sub(new_pos, head.position);
                    let head_dist = geometry::length(from_head);
                    if head_dist < VR_DESKTOP_MIN_HEAD_DIST {
                        let push_dir = geometry::normalize(from_head)
                            .or_else(|| {
                                geometry::normalize(geometry::sub(
                                    self.vr_desktop_pose.position,
                                    head.position,
                                ))
                            })
                            .unwrap_or([0.0, 0.0, -1.0]);
                        new_pos = geometry::add(
                            head.position,
                            geometry::scale(push_dir, VR_DESKTOP_MIN_HEAD_DIST),
                        );
                    }
                    let new_orient =
                        geometry::screen_facing_head_with_roll(new_pos, head).unwrap_or(orient_est);
                    self.vr_desktop_pose = RigidPose {
                        position: new_pos,
                        orientation: new_orient,
                    };
                    self.vr_desktop_grab = Some(grab);
                    self.publish_vr_desktop(false);

                    let eye = input.head.map_or([0.0; 3], |h| h.position);
                    if let Some((pose, length)) = geometry::beam_pose(aim.position, target_hit, eye)
                    {
                        grab_beam = Some(OverlayQuad::new(BEAM, pose, [BEAM_WIDTH, length]));
                    }
                }
            } else if input.focused {
                for hand in [RIGHT, LEFT] {
                    // Rising-edge grip prevents sweeping a VRChat Fist gesture across
                    // the screen, keyboard or bubble from unintentionally yanking them.
                    if grip_pressed[hand] && !self.prev_grip_pressed[hand] {
                        if let Some((distance, point)) = targets[hand].grab_hit() {
                            let local_offset = geometry::rotate(
                                geometry::conjugate(self.vr_desktop_pose.orientation),
                                geometry::sub(point, self.vr_desktop_pose.position),
                            );
                            self.vr_desktop_grab = Some(VrDesktopGrab {
                                hand,
                                distance: distance.clamp(VR_DESKTOP_MIN_DIST, VR_DESKTOP_MAX_DIST),
                                local_offset,
                            });
                            self.release_desktop_pointer();
                            self.release_keyboard();
                            if let Some(aim) = input.aim[hand] {
                                let eye = input.head.map_or([0.0; 3], |h| h.position);
                                if let Some((pose, length)) =
                                    geometry::beam_pose(aim.position, point, eye)
                                {
                                    grab_beam =
                                        Some(OverlayQuad::new(BEAM, pose, [BEAM_WIDTH, length]));
                                }
                            }
                            break;
                        }
                    }
                }
            }

            let grabbing_hand = self.vr_desktop_grab.map(|g| g.hand);
            let click_active_hand = (self.desktop_left
                || self.desktop_right
                || self.desktop_middle
                || self.click.is_engaged())
            .then_some(self.click_hand)
            .flatten();
            let gates = watch.gates();
            let gates = [LEFT, RIGHT].map(|hand| {
                if targets[hand].is_any_hit()
                    || grabbing_hand == Some(hand)
                    || click_active_hand == Some(hand)
                {
                    HandGate::Blocked
                } else {
                    gates[hand]
                }
            });
            output.forwarded_inputs = self.gate.forward_gated(raw.inputs, gates);

            // Recompute keyboard & bubble anchor after any grab movement so both
            // stay rigidly anchored beneath the desktop screen on the same frame,
            // and compose KEYBOARD / KEYBOARD_BUBBLE before BEAM/CURSOR.
            let post_anchor = keyboard_supported
                .then(|| KeyboardAnchor::below_quad(self.vr_desktop_pose, self.vr_desktop_size));
            if let Some(anchor) = post_anchor {
                Self::push_keyboard_and_bubble_quads(anchor, presence, output);
            }
            if !presence.accepts_keyboard_input {
                self.release_keyboard();
            }
            if let Some(beam) = grab_beam {
                output.quads.push(beam);
            }

            if self.vr_desktop_grab.is_none() {
                for hand in [LEFT, RIGHT] {
                    let aiming = targets[hand].is_any_hit();
                    let raw_mask = entry_button_mask(input.inputs[hand]);
                    if aiming && !self.vr_was_aiming[hand] {
                        self.vr_entry_blocked_mask[hand] = raw_mask;
                    } else if aiming {
                        self.vr_entry_blocked_mask[hand] &= raw_mask;
                    } else {
                        self.vr_entry_blocked_mask[hand] = 0;
                    }
                    self.vr_was_aiming[hand] = aiming;
                }
                self.point_desktop(
                    input,
                    post_anchor,
                    presence,
                    targets,
                    dt,
                    now_s,
                    output,
                    true,
                );
            } else {
                self.vr_was_aiming = [false; 2];
                self.vr_entry_blocked_mask = [0; 2];
                self.hand_triggers = [TriggerLatch::default(); 2];
                self.keyboard_presence.set_bubble_hovered(false, now_s);
                self.sync_keyboard_bubble_visual(false);
                self.release_desktop_pointer();
                self.release_keyboard();
            }
        } else {
            self.vr_was_aiming = [false; 2];
            self.vr_entry_blocked_mask = [0; 2];
            self.hand_triggers = [TriggerLatch::default(); 2];
            self.keyboard_presence.set_bubble_hovered(false, now_s);
            self.sync_keyboard_bubble_visual(false);
            output.forwarded_inputs = self.gate.forward_gated(raw.inputs, watch.gates());
            self.release_desktop_pointer();
            self.release_keyboard();
            self.aim_filter.reset();
        }
        self.prev_grip_pressed = grip_pressed;
        if let Some(fill) = gesture.ring {
            self.ring(raw, fill, output);
        }
        if self.open {
            output.goo.extend(streamers.quad);
        }
        output.foreground_goo.extend(watch.quad);
        self.request_desktop_layer(input, output);
        self.append_space_drag_bits(now, output);
        self.apply_brightness(output);
    }

    fn surface_layer_created(
        &mut self,
        window: snail_openxr_client::NativeWindow,
        width: u32,
        height: u32,
    ) {
        if let Some(desktop) = &self.desktop {
            desktop.layer().set_window(Some((window, width, height)));
        }
    }

    fn surface_layer_destroyed(&mut self) {
        if let Some(desktop) = &self.desktop {
            if !desktop
                .layer()
                .clear_window_and_wait(std::time::Duration::from_millis(100))
            {
                log::warn!("SnailXR desktop layer decoder did not release window within 100 ms");
            }
        }
    }

    /// The standalone desktop recentres where the user looks, like the
    /// in-VR screen and the menu (gaze recenter plan §2): upright it keeps
    /// the head's heading on the horizon, lying down it follows the gaze.
    fn desktop_anchor(&self, head: RigidPose) -> RigidPose {
        RigidPose {
            position: head.position,
            orientation: geometry::place_in_gaze(head, 1.0, 0.0).orientation,
        }
    }

    fn latest_image(&mut self, layer: usize, uploaded_revision: u64) -> Option<Arc<OverlayImage>> {
        let newer =
            |image: Arc<OverlayImage>| (image.revision > uploaded_revision).then_some(image);
        match layer {
            PANEL => self.renderer.panel_image().and_then(newer),
            RING => self
                .renderer
                .ring_image()
                .and_then(|(_, image)| newer(image)),
            BEAM | BEAM_2 => newer(self.beam.clone()),
            CURSOR | CURSOR_2 => newer(self.cursor.clone()),
            KEYBOARD => self.renderer.keyboard_image().and_then(newer),
            KEYBOARD_BUBBLE => self.renderer.keyboard_bubble_image().and_then(newer),
            _ => None,
        }
    }
}

fn image_from(canvas: &Canvas) -> OverlayImage {
    let bounds = canvas.bounds();
    OverlayImage {
        width: bounds.w as u32,
        height: bounds.h as u32,
        revision: 1,
        rgba: canvas.as_bytes().to_vec(),
    }
}

/// Soft white line, brightest at the tip (row 0) and fading to the controller.
fn beam_image() -> OverlayImage {
    let [width, height] = BEAM_PIXELS;
    let mut canvas = Canvas::new(width, height);
    let half = width as f32 * 0.5;
    for y in 0..height {
        let along = 1.0 - y as f32 / (height - 1) as f32;
        let row_alpha = 0.15 + 0.75 * along;
        for x in 0..width {
            let across = 1.0 - ((x as f32 + 0.5 - half).abs() / half);
            let alpha = row_alpha * across.max(0.0).powf(1.5);
            let color = Color::WHITE.with_alpha((alpha * 255.0).round() as u8);
            canvas.fill_rect(Rect::new(x as f32, y as f32, 1.0, 1.0), color);
        }
    }
    image_from(&canvas)
}

/// White dot with a dark rim, readable on light and dark widgets.
fn cursor_image() -> OverlayImage {
    let mut canvas = Canvas::new(CURSOR_PIXELS, CURSOR_PIXELS);
    let center = Point::new(CURSOR_PIXELS as f32 * 0.5, CURSOR_PIXELS as f32 * 0.5);
    canvas.fill_circle(center, 20.0, Color::BLACK.with_alpha(150));
    canvas.fill_circle(center, 14.0, Color::WHITE);
    image_from(&canvas)
}

#[cfg(test)]
mod tests {
    use snail_core::{ClockDomain, ControllerInputSnapshot, TimestampNs};

    use super::*;
    use crate::settings::{MenuHold, QuestSettings};

    const B: u16 = touch_plus_buttons::B as u16;

    fn overlay(hold_seconds: f32) -> MenuOverlay {
        MenuOverlay::new(MenuSetup {
            settings: QuestSettings {
                menu_hold: MenuHold::from_seconds(hold_seconds).unwrap(),
                ..QuestSettings::default()
            },
            settings_dir: None,
            links: None,
            open_at_start: false,
            battery: None,
        })
        .unwrap()
    }

    fn input(ms: u64, right_buttons: u16, trigger: f32) -> OverlayFrameInput {
        // Head at 1.6 m looking down -Z; right controller aiming at the panel.
        OverlayFrameInput {
            display_time: TimestampNs::new(ClockDomain::Headset, ms * 1_000_000),
            reference_space_generation: ReferenceSpaceGeneration::INITIAL,
            focused: true,
            head: Some(RigidPose {
                position: [0.0, 1.6, 0.0],
                orientation: [0.0, 0.0, 0.0, 1.0],
            }),
            aim: [
                None,
                Some(RigidPose {
                    position: [0.2, 1.3, -0.3],
                    orientation: [0.0, 0.0, 0.0, 1.0],
                }),
            ],
            inputs: [
                Some(ControllerInputSnapshot::ZERO),
                Some(ControllerInputSnapshot {
                    buttons_pressed: right_buttons,
                    buttons_touched: right_buttons,
                    trigger,
                    ..ControllerInputSnapshot::ZERO
                }),
            ],
            display_refresh: snail_openxr_client::DisplayRefresh::new(72.0, &[72.0, 90.0, 120.0]),
            desktop_shape: None,
            grip: [None; 2],
            goo_available: false,
            opacity_available: true,
        }
    }

    fn step(menu: &mut MenuOverlay, frame: &OverlayFrameInput) -> OverlayFrameOutput {
        let mut output = OverlayFrameOutput {
            forwarded_inputs: frame.inputs,
            ..OverlayFrameOutput::default()
        };
        menu.frame(frame, &mut output);
        output
    }

    fn layers(output: &OverlayFrameOutput) -> Vec<usize> {
        output.quads.iter().map(|quad| quad.layer).collect()
    }

    /// Lying on the back at 0.5 m: the face looks up (+Y), the top of the
    /// head points toward -Z.
    fn lying_on_the_back(mut frame: OverlayFrameInput) -> OverlayFrameInput {
        frame.head = Some(RigidPose {
            position: [0.0, 0.5, 0.0],
            orientation: geometry::from_axes([-1.0, 0.0, 0.0], [0.0, 0.0, -1.0], [0.0, -1.0, 0.0]),
        });
        frame
    }

    fn near(a: [f32; 3], b: [f32; 3]) -> bool {
        (0..3).all(|i| (a[i] - b[i]).abs() < 1e-3)
    }

    #[test]
    fn menu_opens_where_the_user_looks_lying_on_the_back() {
        let mut menu = overlay(3.0);
        let mut output = OverlayFrameOutput::default();
        menu.open(&lying_on_the_back(input(0, 0, 0.0)), &mut output);
        let pose = menu.panel_pose;
        // On the ceiling, nudged toward the chin, facing down at the eyes.
        assert!(
            near(pose.position, [0.0, 0.5 + PANEL_DISTANCE, PANEL_DROP]),
            "{pose:?}"
        );
        assert!(near(
            geometry::rotate(pose.orientation, [0.0, 0.0, 1.0]),
            [0.0, -1.0, 0.0]
        ));
        assert!(near(
            geometry::rotate(pose.orientation, geometry::UP),
            [0.0, 0.0, -1.0]
        ));

        // Pointing up from the lying pose hits the ceiling panel and places CURSOR + BEAM.
        let mut pointing = lying_on_the_back(input(10, 0, 0.0));
        pointing.aim[RIGHT] = pointing.head;
        let frame_out = step(&mut menu, &pointing);
        let cursor = frame_out
            .quads
            .iter()
            .find(|quad| quad.layer == CURSOR)
            .expect("laser hits ceiling panel");
        assert!(cursor.pose.position[1] > 1.5, "{:?}", cursor.pose);
        assert!(frame_out.quads.iter().any(|quad| quad.layer == BEAM));

        // Upright, the menu still opens on the horizon as before.
        let mut menu = overlay(3.0);
        menu.open(&input(0, 0, 0.0), &mut output);
        let head = input(0, 0, 0.0).head.unwrap();
        assert_eq!(
            menu.panel_pose,
            geometry::place_in_front(head, PANEL_DISTANCE, PANEL_DROP)
        );
    }

    #[test]
    fn menu_tap_opens_the_screen_where_the_user_looks_lying_on_the_back() {
        let mut menu = overlay(3.0);
        let lying = |ms: u64, left: u16| {
            let mut frame = lying_on_the_back(input(ms, 0, 0.0));
            frame.inputs[LEFT] = Some(ControllerInputSnapshot {
                buttons_pressed: left,
                buttons_touched: left,
                ..ControllerInputSnapshot::ZERO
            });
            frame
        };
        for (ms, left) in [(0, MENU), (60, 0)] {
            step(&mut menu, &lying(ms, left));
        }
        assert!(menu.vr_desktop_open);
        let pose = menu.vr_desktop_pose;
        assert!(
            near(
                pose.position,
                [
                    0.0,
                    0.5 + VR_DESKTOP_DEFAULT_DISTANCE,
                    VR_DESKTOP_DEFAULT_DROP
                ]
            ),
            "{pose:?}"
        );
        // Faces the eyes (from just below their line), upright like the head.
        let normal = geometry::rotate(pose.orientation, [0.0, 0.0, 1.0]);
        assert!(normal[1] < -0.99, "{normal:?}");
        assert!(geometry::rotate(pose.orientation, geometry::UP)[2] < -0.99);

        // Keyboard and bubble stay anchored beneath the ceiling monitor (toward the chin).
        let anchor = KeyboardAnchor::below_quad(pose, menu.vr_desktop_size);
        assert!(anchor.kbd_pose.position[2] > pose.position[2]);
        assert!(anchor.bubble_pose.position[2] > pose.position[2]);
        assert!(geometry::rotate(anchor.kbd_pose.orientation, [0.0, 0.0, 1.0])[1] < -0.5);

        // The watch's Monitor button produces the exact same ceiling pose.
        let desktop = DesktopHandle::default();
        desktop.begin_session(true);
        desktop.set_overlay_available(true);
        let mut watch_menu = MenuOverlay::new(MenuSetup {
            settings: QuestSettings::default(),
            settings_dir: None,
            links: Some(MenuLinks {
                connection: crate::connection::ConnectionStatusHandle::new(None),
                remote: crate::remote_settings::RemoteSettingsHandle::default(),
                target: crate::connection::ServerTargetHandle::new(None),
                discovery: None,
                video: None,
                desktop: Some(desktop),
            }),
            open_at_start: false,
            battery: None,
        })
        .unwrap();
        let mut watch_out = OverlayFrameOutput::default();
        watch_menu.press_monitor(&lying(0, 0), true, &mut watch_out);
        assert!(watch_menu.vr_desktop_open);
        assert_eq!(watch_menu.vr_desktop_pose, pose);

        // Closing and reopening with the head turned recentres again.
        for (ms, left) in [(1_000, MENU), (1_060, 0)] {
            step(&mut menu, &lying(ms, left));
        }
        assert!(
            !menu.vr_desktop_open,
            "a Menu tap on an open screen closes it"
        );
        let upright = |ms: u64, left: u16| {
            let mut frame = input(ms, 0, 0.0);
            frame.inputs[LEFT] = lying(ms, left).inputs[LEFT];
            frame
        };
        for (ms, left) in [(2_000, MENU), (2_060, 0)] {
            step(&mut menu, &upright(ms, left));
        }
        assert!(menu.vr_desktop_open);
        assert!(
            menu.vr_desktop_pose.position[2] < -1.0,
            "back in front of the eyes"
        );
    }

    #[test]
    fn standalone_desktop_recentres_where_the_user_looks() {
        let menu = overlay(3.0);
        let layout = snail_openxr_client::DesktopLayout {
            curved: false,
            ..snail_openxr_client::DesktopLayout::default()
        };
        let head = lying_on_the_back(input(0, 0, 0.0)).head.unwrap();
        let anchor = menu.desktop_anchor(head);
        assert_eq!(anchor.position, head.position);
        // The cylinder (default) is centred on the anchor and faces along its -Z.
        assert!(near(
            geometry::rotate(anchor.orientation, [0.0, 0.0, -1.0]),
            geometry::UP
        ));
        let shape = snail_openxr_client::desktop_shape(anchor, layout, [1920, 1080]);
        let snail_openxr_client::DesktopShape::Quad { pose, .. } = shape else {
            panic!("flat by default: {shape:?}");
        };
        assert!(
            near(pose.position, [0.0, 0.5 + layout.distance_m, 0.0]),
            "{pose:?}"
        );
        assert!(near(
            geometry::rotate(pose.orientation, [0.0, 0.0, 1.0]),
            [0.0, -1.0, 0.0]
        ));

        // Default curved layout (cylinder) also lands overhead and hits cleanly along +Y.
        let curved_layout = snail_openxr_client::DesktopLayout::default();
        let curved_shape = snail_openxr_client::desktop_shape(anchor, curved_layout, [1920, 1080]);
        let hit = geometry::ray_hit_desktop([0.0, 0.5, 0.0], geometry::UP, curved_shape)
            .expect("upward ray hits ceiling cylinder");
        assert!(
            (hit.uv[0] - 0.5).abs() < 1e-3 && (hit.uv[1] - 0.5).abs() < 1e-3,
            "{:?}",
            hit.uv
        );
        assert!(
            near(hit.point, [0.0, 0.5 + curved_layout.distance_m, 0.0]),
            "{:?}",
            hit.point
        );
        let (kbd_pose, _) =
            geometry::keyboard_below_desktop(curved_shape, keyboard::KEYBOARD_ASPECT);
        assert!(kbd_pose.position[2] > 0.0);
        assert!(geometry::rotate(kbd_pose.orientation, [0.0, 0.0, 1.0])[1] < -0.5);

        // Upright, the anchor is the head's heading, as before.
        let head = input(0, 0, 0.0).head.unwrap();
        let anchor = menu.desktop_anchor(head);
        let before = snail_openxr_client::desktop_anchor(head);
        assert_eq!(anchor.position, before.position);
        for axis in [[1.0, 0.0, 0.0], geometry::UP, [0.0, 0.0, 1.0]] {
            assert!(near(
                geometry::rotate(anchor.orientation, axis),
                geometry::rotate(before.orientation, axis)
            ));
        }
    }

    #[test]
    fn brightness_dims_content_and_keyboard_but_never_the_menu() {
        let mut menu = overlay(3.0);
        let output = step(&mut menu, &input(0, 0, 0.0));
        assert_eq!(output.brightness.dimmed(), None, "100 % by default");

        let half = crate::settings::Brightness::from_percent(50.0).unwrap();
        menu.brightness = half;
        let pose = RigidPose::IDENTITY;
        let mut output = OverlayFrameOutput {
            quads: [
                PANEL,
                BEAM,
                CURSOR,
                KEYBOARD,
                KEYBOARD_BUBBLE,
                BEAM_2,
                CURSOR_2,
            ]
            .map(|layer| OverlayQuad::new(layer, pose, [1.0, 1.0]))
            .to_vec(),
            ..OverlayFrameOutput::default()
        };
        menu.apply_brightness(&mut output);
        assert_eq!(output.brightness.scale(), half.color_scale());
        for quad in &output.quads {
            let expected = if matches!(quad.layer, KEYBOARD | KEYBOARD_BUBBLE) {
                half.color_scale()
            } else {
                1.0
            };
            assert_eq!(quad.brightness, expected, "layer {}", quad.layer);
        }
    }

    #[test]
    fn holding_b_opens_after_the_threshold_and_blocks_input() {
        let mut menu = overlay(3.0);
        let mut ms = 0;
        // Short use of B (VRChat radial) passes through and opens nothing.
        while ms <= 800 {
            let output = step(&mut menu, &input(ms, B, 0.0));
            assert_eq!(output.forwarded_inputs[1].unwrap().buttons_pressed, B);
            assert!(output.quads.is_empty());
            ms += 10;
        }
        step(&mut menu, &input(ms, 0, 0.0));
        assert!(!menu.open);

        let start = ms + 100;
        let mut opened_at = None;
        for t in (start..start + 3_200).step_by(10) {
            let output = step(&mut menu, &input(t, B, 0.0));
            if menu.open && opened_at.is_none() {
                opened_at = Some(t - start);
                // The opening frame already tells the PC that B is up.
                assert_eq!(
                    output.forwarded_inputs[1],
                    Some(ControllerInputSnapshot::ZERO)
                );
                assert_eq!(output.haptics.len(), 1);
                assert_eq!(layers(&output)[0], PANEL);
            } else if !menu.open {
                assert_eq!(output.forwarded_inputs[1].unwrap().buttons_pressed, B);
            }
        }
        assert_eq!(opened_at, Some(3_000));
        // Still holding B after opening: neither closes nor leaks B.
        let output = step(&mut menu, &input(start + 3_300, B, 0.0));
        assert!(menu.open);
        assert_eq!(
            output.forwarded_inputs[1],
            Some(ControllerInputSnapshot::ZERO)
        );
        // Releasing that B does not close it (it fired, it was not short).
        step(&mut menu, &input(start + 3_400, 0, 0.0));
        assert!(menu.open);
    }

    #[test]
    fn open_menu_shows_laser_and_cursor_and_short_b_closes() {
        let mut menu = overlay(2.0);
        for t in (0..=2_000).step_by(10) {
            step(&mut menu, &input(t, B, 0.0));
        }
        assert!(menu.open);
        step(&mut menu, &input(2_100, 0, 0.0));
        let output = step(&mut menu, &input(2_110, 0, 0.0));
        // The right controller points straight ahead at the panel.
        assert_eq!(layers(&output), [PANEL, BEAM, CURSOR]);
        let cursor = output.quads[2];
        assert!(cursor.pose.position[2] < -1.0);

        // Short B press closes; B released means nothing leaks afterwards.
        step(&mut menu, &input(2_200, B, 0.0));
        assert!(menu.open);
        let closing = step(&mut menu, &input(2_300, 0, 0.0));
        assert!(!menu.open);
        assert!(closing.quads.is_empty());
        let after = step(&mut menu, &input(2_400, 0, 0.7));
        assert_eq!(after.forwarded_inputs[1].unwrap().trigger, 0.7);
    }

    /// `input` with the «Gota» layer and the right laser aimed from 30 cm
    /// in front of `point` (straight down -Z).
    fn rocio_input(
        ms: u64,
        right_buttons: u16,
        trigger: f32,
        point: [f32; 3],
    ) -> OverlayFrameInput {
        let mut frame = input(ms, right_buttons, trigger);
        frame.goo_available = true;
        frame.aim[RIGHT] = Some(RigidPose {
            position: [point[0], point[1], point[2] + 0.3],
            orientation: [0.0, 0.0, 0.0, 1.0],
        });
        frame
    }

    /// World point of a menu-plane point (metres from the lens centre, y down).
    fn on_menu(menu: &MenuOverlay, point: Point) -> [f32; 3] {
        let local = [point.x - rocio::LAYER_CENTER.x, -(point.y - rocio::LAYER_CENTER.y)];
        offset_pose(menu.panel_pose, local[0], -local[1]).position
    }

    #[test]
    fn watch_shows_on_a_look_and_its_trigger_stays_out_of_the_game() {
        let mut menu = overlay(3.0);
        // Right controller in front of the chest, top face turned to the eyes.
        let position = [0.05, 1.32, -0.25];
        let eye = [0.0, 1.6, 0.0];
        let to_eye = geometry::normalize(geometry::sub(eye, position)).unwrap();
        let x = [1.0, 0.0, 0.0];
        let grip = RigidPose {
            position,
            orientation: geometry::from_axes(
                x,
                to_eye,
                geometry::normalize(geometry::cross(x, to_eye)).unwrap(),
            ),
        };
        let placed = menu
            .watch
            .place(
                grip,
                RigidPose {
                    position: eye,
                    orientation: [0.0, 0.0, 0.0, 1.0],
                },
            )
            .unwrap();
        // The head looks at the watch.
        let back = geometry::normalize(geometry::sub(eye, placed.plane.position)).unwrap();
        let side = geometry::normalize(geometry::cross([0.0, 1.0, 0.0], back)).unwrap();
        let head = RigidPose {
            position: eye,
            orientation: geometry::from_axes(side, geometry::cross(back, side), back),
        };
        let monitor = offset_pose(
            placed.plane,
            watch::MONITOR_CENTER.x,
            watch::MONITOR_CENTER.y,
        )
        .position;
        let normal = geometry::rotate(placed.plane.orientation, [0.0, 0.0, 1.0]);
        let frame = |ms: u64, aimed: bool, left_trigger: f32| {
            let mut frame = input(ms, 0, 0.0);
            frame.goo_available = true;
            frame.head = Some(head);
            frame.grip[RIGHT] = Some(grip);
            frame.aim[LEFT] = aimed.then_some(RigidPose {
                position: geometry::add(monitor, geometry::scale(normal, 0.3)),
                orientation: placed.plane.orientation,
            });
            frame.inputs[LEFT] = Some(ControllerInputSnapshot {
                trigger: left_trigger,
                ..ControllerInputSnapshot::ZERO
            });
            frame
        };

        // Not yet: the look must last a quarter of a second.
        assert!(step(&mut menu, &frame(0, false, 0.0))
            .foreground_goo
            .is_empty());
        // The watch thread paints the face at startup; the layer waits for it.
        let mut ms = 300;
        let started = std::time::Instant::now();
        let output = loop {
            let output = step(&mut menu, &frame(ms, false, 0.0));
            if !output.foreground_goo.is_empty() || started.elapsed().as_secs() > 5 {
                break output;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
            ms += 10;
        };
        assert!(!menu.open);
        assert_eq!(output.foreground_goo.len(), 1);
        assert_eq!(output.foreground_goo[0].layer, GOO_WATCH);
        assert_eq!(output.foreground_goo[0].size, watch::WATCH_SIZE_M);

        // Popped in; the left laser arrives with the trigger released.
        ms += 2_000;
        let output = step(&mut menu, &frame(ms, true, 0.0));
        assert!(output.foreground_quads.iter().any(|q| q.layer == BEAM));
        assert!(output.foreground_quads.iter().any(|q| q.layer == CURSOR));
        assert_eq!(output.haptics.len(), 1, "hover tick");
        // Pulling it presses Monitor and the game does not see the pull.
        let output = step(&mut menu, &frame(ms + 10, true, 0.9));
        assert!(output.desktop_recenter, "Monitor recentres the desktop");
        assert_eq!(output.forwarded_inputs[LEFT].unwrap().trigger, 0.0);
        // Leaving with the trigger held keeps it masked until released.
        let output = step(&mut menu, &frame(ms + 20, false, 0.9));
        assert!(!output.desktop_recenter);
        assert_eq!(output.forwarded_inputs[LEFT].unwrap().trigger, 0.0);
        step(&mut menu, &frame(ms + 30, false, 0.0));
        let output = step(&mut menu, &frame(ms + 40, false, 0.8));
        assert_eq!(output.forwarded_inputs[LEFT].unwrap().trigger, 0.8);

        // A trigger already held when the laser arrives is the game's.
        let output = step(&mut menu, &frame(ms + 50, true, 0.8));
        assert!(!output.desktop_recenter);
        assert_eq!(output.forwarded_inputs[LEFT].unwrap().trigger, 0.8);
        assert!(!output.foreground_quads.iter().any(|q| q.layer == BEAM));
    }

    /// A PC with clips on: the bubble pops in with the menu, a tap unfolds
    /// it and «Save clip» asks the PC for a clip.
    #[test]
    fn streamers_bubble_unfolds_and_saves_a_clip() {
        use snail_protocol::{
            ClipResult, Message, Sequence, SettingApply, SettingDescriptor, SettingId,
            SettingRange, SettingValue, SettingsSnapshot, StreamersFlags, StreamersStatus,
            WireList,
        };
        let remote = crate::remote_settings::RemoteSettingsHandle::default();
        remote.begin_session(true);
        remote.begin_streamers(true);
        let setting = |id, value, range| SettingDescriptor {
            id,
            value,
            range,
            apply: SettingApply::Live,
        };
        let options = |options| SettingRange::Enum { options };
        let settings = [
            setting(
                SettingId::CLIPS_ENABLED,
                SettingValue::Bool(true),
                SettingRange::Bool,
            ),
            setting(SettingId::CLIP_SECONDS, SettingValue::Enum(3), options(11)),
            setting(SettingId::CLIP_QUALITY, SettingValue::Enum(1), options(3)),
            setting(
                SettingId::CLIP_MIC,
                SettingValue::Bool(false),
                SettingRange::Bool,
            ),
            setting(
                SettingId::MIRROR_ENABLED,
                SettingValue::Bool(false),
                SettingRange::Bool,
            ),
            setting(
                SettingId::SPECTATOR_RESOLUTION,
                SettingValue::Enum(1),
                options(3),
            ),
            setting(SettingId::SPECTATOR_VIEW, SettingValue::Enum(0), options(2)),
            setting(SettingId::CLIP_CODEC, SettingValue::Enum(0), options(3)),
        ];
        assert!(remote.receive(&Message::SettingsSnapshot(SettingsSnapshot {
            sequence: Sequence::new(1),
            revision: 1,
            settings: WireList::new(&settings),
        })));
        assert!(remote.receive(&Message::StreamersStatus(StreamersStatus {
            sequence: Sequence::new(0),
            result: ClipResult::Report,
            flags: StreamersFlags::RECORDING,
            codecs: 1,
            buffered_ms: 30_000,
            ram_kib: 80_000,
            last_clip_ms: 0,
            mirror_fps_x10: 0,
            saved_clips: 0,
        })));
        let mut menu = MenuOverlay::new(MenuSetup {
            settings: QuestSettings {
                menu_hold: MenuHold::from_seconds(2.0).unwrap(),
                ..QuestSettings::default()
            },
            settings_dir: None,
            links: Some(MenuLinks {
                connection: crate::connection::ConnectionStatusHandle::new(None),
                remote: remote.clone(),
                target: crate::connection::ServerTargetHandle::new(None),
                discovery: None,
                video: None,
                desktop: None,
            }),
            open_at_start: false,
            battery: None,
        })
        .unwrap();
        let away = [5.0, 5.0, 5.0];
        for t in (0..=2_000).step_by(10) {
            step(&mut menu, &rocio_input(t, B, 0.0, away));
        }
        assert!(menu.open);
        let mut ms = 2_100;
        let started = std::time::Instant::now();
        loop {
            let output = step(&mut menu, &rocio_input(ms, 0, 0.0, away));
            if output.goo.iter().any(|goo| goo.layer == GOO_STREAMERS) {
                break;
            }
            assert!(started.elapsed().as_secs() < 5, "the bubble never showed");
            std::thread::sleep(std::time::Duration::from_millis(5));
            ms += 10;
        }
        // Settle, point at the folded drop and pull: it unfolds.
        for _ in 0..200 {
            ms += 10;
            step(&mut menu, &rocio_input(ms, 0, 0.0, away));
        }
        let drop = on_menu(&menu, streamers::BUBBLE_CENTER);
        ms += 10;
        let hovering = step(&mut menu, &rocio_input(ms, 0, 0.0, drop));
        assert!(
            layers(&hovering).contains(&CURSOR),
            "the laser is on the bubble"
        );
        ms += 10;
        step(&mut menu, &rocio_input(ms, 0, 1.0, drop));
        assert!(menu.streamers.bubble.animating(ms as f64 * 1e-3));
        ms += 10;
        step(&mut menu, &rocio_input(ms, 0, 0.0, drop));
        for _ in 0..200 {
            ms += 10;
            step(&mut menu, &rocio_input(ms, 0, 0.0, away));
        }
        // «Save clip» (panel picture 192, 240).
        let save = on_menu(
            &menu,
            StreamersBubble::panel_point(Point::new(192.0, 240.0)),
        );
        ms += 10;
        step(&mut menu, &rocio_input(ms, 0, 0.0, save));
        assert_eq!(menu.streamers.hover, Some(Control::Save));
        ms += 10;
        step(&mut menu, &rocio_input(ms, 0, 1.0, save));
        assert!(
            remote.snapshot().streamers.save.is_some(),
            "a save was queued"
        );
        assert_eq!(menu.streamers.save, SaveView::Saving);

        // Deliver Saved status, release trigger, and verify toast expires after 6s.
        assert_eq!(
            remote.take_outgoing(Sequence::new(1)),
            Some(crate::remote_settings::Outgoing::Query)
        );
        let save_seq = Sequence::new(42);
        assert!(remote.take_outgoing(save_seq).is_some());
        assert!(remote.receive(&Message::StreamersStatus(StreamersStatus {
            sequence: save_seq,
            result: ClipResult::Saved,
            flags: StreamersFlags::RECORDING,
            codecs: 1,
            buffered_ms: 30_000,
            ram_kib: 80_000,
            last_clip_ms: 30_000,
            mirror_fps_x10: 0,
            saved_clips: 1,
        })));
        ms += 10;
        step(&mut menu, &rocio_input(ms, 0, 0.0, save));
        assert_eq!(menu.streamers.save, SaveView::Saved(30));
        ms += 6_100;
        step(&mut menu, &rocio_input(ms, 0, 0.0, away));
        assert_eq!(menu.streamers.save, SaveView::Idle);

        // Dragging the slider off-panel still commits CLIP_SECONDS on trigger release.
        let slider_start = on_menu(
            &menu,
            StreamersBubble::panel_point(Point::new(50.0, 190.0)),
        );
        ms += 10;
        step(&mut menu, &rocio_input(ms, 0, 0.0, slider_start));
        ms += 10;
        step(&mut menu, &rocio_input(ms, 0, 1.0, slider_start));
        assert!(menu.streamers.dragging.is_some());
        ms += 10;
        step(&mut menu, &rocio_input(ms, 0, 1.0, away));
        assert!(menu.streamers.dragging.is_some());
        ms += 10;
        step(&mut menu, &rocio_input(ms, 0, 0.0, away));
        assert!(menu.streamers.dragging.is_none());
        assert!(remote.snapshot().pending.is_some());

        // Session restart resets local/save state cleanly.
        remote.end_session();
        remote.begin_session(false);
        ms += 10;
        step(&mut menu, &rocio_input(ms, 0, 0.0, away));
        assert!(!menu.streamers.available);
        assert!(menu.streamers.local.is_none());
        assert_eq!(menu.streamers.save, SaveView::Idle);
    }

    #[test]
    fn rocio_menu_swaps_the_chosen_drop_into_the_lens() {
        let mut menu = overlay(2.0);
        let away = [5.0, 5.0, 5.0];
        for t in (0..=2_000).step_by(10) {
            step(&mut menu, &rocio_input(t, B, 0.0, away));
        }
        assert!(menu.open);
        // The menu thread paints the atlas at startup; the liquid waits for it.
        let mut ms = 2_100;
        let started = std::time::Instant::now();
        let output = loop {
            let output = step(&mut menu, &rocio_input(ms, 0, 0.0, away));
            if !output.goo.is_empty() || started.elapsed().as_secs() > 5 {
                break output;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
            ms += 10;
        };
        assert_eq!(output.goo.len(), 1);
        assert_eq!(output.goo[0].layer, GOO_MENU);
        assert_eq!(output.goo[0].pose, menu.panel_pose);
        let panel = output.quads.iter().find(|quad| quad.layer == PANEL).unwrap();
        let shift = geometry::sub(panel.pose.position, menu.panel_pose.position);
        assert!((shift[0] + rocio::LAYER_CENTER.x).abs() < 1e-4, "lens right of the drops");

        // Let the opening pop settle, then point at Audio and pull.
        ms += 2_000;
        step(&mut menu, &rocio_input(ms, 0, 0.0, away));
        let now = ms as f64 * 1e-3;
        let audio = on_menu(&menu, menu.rocio.motion(Bubble::Audio, now).center);
        ms += 10;
        let hovering = step(&mut menu, &rocio_input(ms, 0, 0.0, audio));
        assert_eq!(menu.rocio.hovered(), Some(Bubble::Audio));
        assert_eq!(
            layers(&hovering),
            [PANEL, BEAM, CURSOR],
            "PANEL must compose before BEAM and CURSOR so the laser dot stays visible"
        );
        // Trigger hysteresis survives across open-menu frames (pointer is not reset every frame).
        ms += 10;
        let choose_out = step(&mut menu, &rocio_input(ms, 0, 1.0, audio));
        assert_eq!(menu.rocio.active(), Bubble::Audio);
        ms += 10;
        let hold_out = step(&mut menu, &rocio_input(ms, 0, 0.5, away));
        assert!(
            menu.rocio_primary,
            "trigger at 0.5 (> 0.4 release) stays held"
        );

        let mut haptics = choose_out.haptics.len() + hold_out.haptics.len();
        let mut hidden = false;
        for _ in 0..150 {
            ms += 10;
            let output = step(&mut menu, &rocio_input(ms, 0, 0.0, away));
            haptics += output.haptics.len();
            hidden |= !output.quads.iter().any(|quad| quad.layer == PANEL);
        }
        assert_eq!(haptics, 2, "anticipation and landing");
        assert!(hidden, "the lens screen hides while it changes");
        assert_eq!(menu.shown_bubble, Some(Bubble::Audio));
        assert!(menu.open, "choosing a drop does not close the menu");
    }

    #[test]
    fn without_the_gota_layer_the_menu_is_the_classic_panel() {
        let mut menu = overlay(2.0);
        for t in (0..=2_000).step_by(10) {
            step(&mut menu, &input(t, B, 0.0));
        }
        let output = step(&mut menu, &input(2_100, 0, 0.0));
        assert!(output.goo.is_empty());
        assert_eq!(output.quads[0].pose, menu.panel_pose);
        assert_eq!(menu.rocio_layout, Some(false));
    }

    #[test]
    fn ring_appears_after_one_second_of_b() {
        let mut menu = overlay(3.0);
        for t in (0..1_000).step_by(10) {
            assert!(step(&mut menu, &input(t, B, 0.0)).quads.is_empty(), "{t}");
        }
        step(&mut menu, &input(1_500, B, 0.0));
        // The menu thread paints the ring asynchronously (after its first panel).
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while menu.renderer.ring_image().is_none() {
            assert!(std::time::Instant::now() < deadline, "ring never painted");
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        let output = step(&mut menu, &input(1_510, B, 0.0));
        assert_eq!(layers(&output), [RING]);
        let ring = output.quads[0];
        assert!((ring.pose.position[1] - (1.3 + RING_LIFT)).abs() < 1e-5);
    }

    #[test]
    fn lost_focus_resets_the_gesture() {
        let mut menu = overlay(2.0);
        for t in (0..1_500).step_by(10) {
            step(&mut menu, &input(t, B, 0.0));
        }
        let mut unfocused = input(1_500, B, 0.0);
        unfocused.focused = false;
        step(&mut menu, &unfocused);
        for t in (1_510..3_000).step_by(10) {
            step(&mut menu, &input(t, B, 0.0));
        }
        assert!(!menu.open, "the count restarted when focus came back");
        step(&mut menu, &input(3_600, B, 0.0));
        assert!(menu.open);
    }

    #[test]
    fn opens_by_itself_when_asked_and_requests_the_saved_refresh_rate() {
        let mut menu = MenuOverlay::new(MenuSetup {
            settings: QuestSettings {
                refresh_hz: Some(90),
                ..QuestSettings::default()
            },
            settings_dir: None,
            links: None,
            open_at_start: true,
            battery: None,
        })
        .unwrap();
        let mut unfocused = input(0, 0, 0.0);
        unfocused.focused = false;
        let output = step(&mut menu, &unfocused);
        assert!(!menu.open, "waits for focus");
        // The rate is asked for as soon as the runtime lists its rates.
        assert_eq!(output.request_refresh_hz, Some(90.0));
        let output = step(&mut menu, &input(10, 0, 0.0));
        assert!(menu.open);
        assert_eq!(output.request_refresh_hz, None, "asked once");
        // A short B press closes it like any other opening.
        step(&mut menu, &input(30, B, 0.0));
        step(&mut menu, &input(130, 0, 0.0));
        assert!(!menu.open);
    }

    #[test]
    fn static_layers_upload_once() {
        let mut menu = overlay(3.0);
        let specs = menu.layer_specs();
        assert_eq!(specs.len(), 8);
        assert!(specs.len() <= snail_openxr_client::MAX_OVERLAY_LAYERS);
        for layer in [BEAM, CURSOR, BEAM_2, CURSOR_2] {
            let image = menu.latest_image(layer, 0).unwrap();
            assert!(image.matches(specs[layer]));
            assert!(menu.latest_image(layer, image.revision).is_none());
        }
        assert!(menu.latest_image(9, 0).is_none());
    }

    #[test]
    fn menu_tap_toggles_vr_desktop_blocks_aiming_hand_and_grabs() {
        const Y: u16 = touch_plus_buttons::Y as u16;
        let mut menu = overlay(3.0);

        let frame_with = |ms: u64,
                          left_btn: u16,
                          right_aim: RigidPose,
                          right_trigger: f32,
                          right_grip: f32|
         -> OverlayFrameInput {
            OverlayFrameInput {
                display_time: TimestampNs::new(ClockDomain::Headset, ms * 1_000_000),
                reference_space_generation: ReferenceSpaceGeneration::INITIAL,
                focused: true,
                head: Some(RigidPose {
                    position: [0.0, 1.6, 0.0],
                    orientation: [0.0, 0.0, 0.0, 1.0],
                }),
                aim: [
                    Some(RigidPose {
                        position: [-0.2, 1.2, -0.3],
                        // Point left hand away (+X) so it does not hit the screen.
                        orientation: geometry::yaw_rotation(-core::f32::consts::FRAC_PI_2),
                    }),
                    Some(right_aim),
                ],
                inputs: [
                    Some(ControllerInputSnapshot {
                        buttons_pressed: left_btn,
                        buttons_touched: left_btn,
                        ..ControllerInputSnapshot::ZERO
                    }),
                    Some(ControllerInputSnapshot {
                        trigger: right_trigger,
                        grip: right_grip,
                        ..ControllerInputSnapshot::ZERO
                    }),
                ],
                display_refresh: snail_openxr_client::DisplayRefresh::new(72.0, &[72.0, 90.0]),
                desktop_shape: None,
                grip: [None; 2],
                goo_available: false,
                opacity_available: true,
            }
        };

        let aim_at_screen = RigidPose {
            position: [0.1, 1.5, -0.3],
            orientation: [0.0, 0.0, 0.0, 1.0],
        };
        let aim_away = RigidPose {
            position: [0.1, 1.5, -0.3],
            orientation: geometry::yaw_rotation(core::f32::consts::FRAC_PI_2),
        };

        // A left Menu tap opens the in-VR desktop overlay; Y alone does nothing.
        step(&mut menu, &frame_with(0, Y, aim_at_screen, 0.0, 0.0));
        step(&mut menu, &frame_with(60, 0, aim_at_screen, 0.0, 0.0));
        step(&mut menu, &frame_with(160, Y, aim_at_screen, 0.0, 0.0));
        step(&mut menu, &frame_with(220, 0, aim_at_screen, 0.0, 0.0));
        step(&mut menu, &frame_with(260, Y, aim_at_screen, 0.0, 0.0));
        assert!(!menu.vr_desktop_open, "Y no longer opens the monitor");
        step(&mut menu, &frame_with(280, 0, aim_at_screen, 0.0, 0.0));
        let opened = step(
            &mut menu,
            &frame_with(320, MENU | Y, aim_at_screen, 0.8, 0.0),
        );
        assert!(menu.vr_desktop_open);
        // Right hand aims at the screen -> blocked from VRChat, keyboard + laser + cursor shown.
        assert_eq!(
            opened.forwarded_inputs[RIGHT],
            Some(ControllerInputSnapshot::ZERO)
        );
        assert_eq!(layers(&opened), [KEYBOARD, BEAM, CURSOR]);
        // Left hand aims away -> passes through to VRChat, minus Menu.
        assert_eq!(opened.forwarded_inputs[LEFT].unwrap().buttons_pressed, Y);

        // Aim right hand away -> trigger passes through to VRChat (after release);
        // only the anchored keyboard quad remains visible.
        step(&mut menu, &frame_with(360, 0, aim_away, 0.0, 0.0));
        let away = step(&mut menu, &frame_with(400, 0, aim_away, 0.9, 0.0));
        assert_eq!(away.forwarded_inputs[RIGHT].unwrap().trigger, 0.9);
        assert_eq!(layers(&away), [KEYBOARD]);

        // Grab with right grip while aiming at screen and move it to the right.
        let before_pos = menu.vr_desktop_pose.position;
        let kbd_before = away.quads[0].pose.position;
        let grab_start = step(&mut menu, &frame_with(450, 0, aim_at_screen, 0.0, 0.8));
        assert!(menu.vr_desktop_grab.is_some());
        assert_eq!(
            layers(&grab_start),
            [KEYBOARD, BEAM],
            "anchored keyboard renders before grab beam so the laser stays visible on top"
        );
        let moved_aim = RigidPose {
            position: [0.6, 1.5, -0.3],
            orientation: [0.0, 0.0, 0.0, 1.0],
        };
        let grabbing = step(&mut menu, &frame_with(480, 0, moved_aim, 0.0, 0.8));
        assert_eq!(
            grabbing.forwarded_inputs[RIGHT],
            Some(ControllerInputSnapshot::ZERO)
        );
        assert!(menu.vr_desktop_pose.position[0] > before_pos[0] + 0.3);
        let kbd_after = grabbing
            .quads
            .iter()
            .find(|q| q.layer == KEYBOARD)
            .unwrap()
            .pose
            .position;
        assert!(
            kbd_after[0] > kbd_before[0] + 0.3,
            "anchored keyboard must follow the grabbed screen"
        );
        // Release grip ends grab.
        step(&mut menu, &frame_with(520, 0, moved_aim, 0.0, 0.0));
        assert!(menu.vr_desktop_grab.is_none());

        // Sweeping across the screen while ALREADY holding grip (e.g. VRChat Fist)
        // must NOT start a grab.
        step(&mut menu, &frame_with(540, 0, aim_away, 0.0, 0.9));
        step(&mut menu, &frame_with(560, 0, moved_aim, 0.0, 0.9));
        assert!(
            menu.vr_desktop_grab.is_none(),
            "already-held grip swept onto screen must not yank it"
        );
        step(&mut menu, &frame_with(580, 0, aim_away, 0.0, 0.0));

        // A second Menu tap closes it; the game never sees Menu itself.
        let closing = step(&mut menu, &frame_with(600, MENU, aim_away, 0.0, 0.0));
        assert!(!menu.vr_desktop_open);
        assert_eq!(closing.forwarded_inputs[LEFT].unwrap().buttons_pressed, 0);
    }

    #[test]
    fn menu_button_only_reaches_the_game_without_an_overlay() {
        let with_menu = |ms: u64, left: u16| {
            let mut frame = input(ms, 0, 0.0);
            frame.inputs[LEFT] = Some(ControllerInputSnapshot {
                buttons_pressed: left,
                buttons_touched: left,
                ..ControllerInputSnapshot::ZERO
            });
            frame
        };
        // Overlay supported: Menu toggles the monitor and never reaches VRChat.
        let mut menu = overlay(3.0);
        let out = step(&mut menu, &with_menu(0, MENU));
        assert!(menu.vr_desktop_open);
        assert_eq!(out.forwarded_inputs[LEFT].unwrap().buttons_pressed, 0);
        // Held: still hidden, and holding does not toggle again.
        let held = step(&mut menu, &with_menu(500, MENU));
        assert!(menu.vr_desktop_open);
        assert_eq!(held.forwarded_inputs[LEFT].unwrap().buttons_pressed, 0);

        // No overlay on this PC: Menu is just another button for the game.
        let desktop = DesktopHandle::default();
        desktop.begin_session(true);
        desktop.set_overlay_available(false);
        let mut menu = MenuOverlay::new(MenuSetup {
            settings: QuestSettings::default(),
            settings_dir: None,
            links: Some(MenuLinks {
                connection: crate::connection::ConnectionStatusHandle::new(None),
                remote: crate::remote_settings::RemoteSettingsHandle::default(),
                target: crate::connection::ServerTargetHandle::new(None),
                discovery: None,
                video: None,
                desktop: Some(desktop),
            }),
            open_at_start: false,
            battery: None,
        })
        .unwrap();
        let out = step(&mut menu, &with_menu(0, MENU));
        assert!(!menu.vr_desktop_open);
        assert_eq!(out.forwarded_inputs[LEFT].unwrap().buttons_pressed, MENU);
    }

    #[test]
    fn space_drag_toggle_row_flips_the_local_setting_and_needs_the_capability() {
        let mut ui = StreamersUi::new(None, Appearance::ALL[0], true, snail_ui::Language::English);
        let values = StreamersValues::default();
        assert!(!streamers_control_enabled(
            Control::SpaceDrag,
            values,
            0,
            false
        ));
        assert!(streamers_control_enabled(
            Control::SpaceDrag,
            values,
            0,
            true
        ));
        let hit = streamers_face::ControlHit {
            control: Control::SpaceDrag,
            stop: None,
        };
        let mut changes = Vec::new();
        streamers_press(&mut ui, LEFT, hit, values, 0.0, &mut changes);
        assert!(ui.space_drag);
        assert_eq!(ui.space_drag_changed, Some(true));
        streamers_press(&mut ui, LEFT, hit, values, 0.1, &mut changes);
        assert!(!ui.space_drag);
        assert_eq!(ui.space_drag_changed, Some(false));
        // Quest-local: nothing is asked of the PC.
        assert!(changes.is_empty());
    }

    #[test]
    fn space_drag_bits_follow_the_menu_button_only_when_negotiated() {
        use crate::menu::menu_button::{DOUBLE_GAP_MS, HOLD_MS};
        let hold_bit = snail_core::touch_plus_buttons::SPACE_DRAG_HOLD as u16;
        let reset_bit = snail_core::touch_plus_buttons::SPACE_DRAG_RESET as u16;
        let with_menu = |ms: u64, left: u16| {
            let mut frame = input(ms, 0, 0.0);
            frame.inputs[LEFT] = Some(ControllerInputSnapshot {
                buttons_pressed: left,
                buttons_touched: left,
                ..ControllerInputSnapshot::ZERO
            });
            frame
        };
        let build = |negotiated: bool, switch_on: bool| {
            let remote = crate::remote_settings::RemoteSettingsHandle::default();
            remote.begin_streamers(true);
            remote.begin_space_drag(negotiated);
            let desktop = DesktopHandle::default();
            desktop.begin_session(true);
            desktop.set_overlay_available(true);
            MenuOverlay::new(MenuSetup {
                settings: QuestSettings {
                    space_drag: switch_on,
                    ..QuestSettings::default()
                },
                settings_dir: None,
                links: Some(MenuLinks {
                    connection: crate::connection::ConnectionStatusHandle::new(None),
                    remote,
                    target: crate::connection::ServerTargetHandle::new(None),
                    discovery: None,
                    video: None,
                    desktop: Some(desktop),
                }),
                open_at_start: false,
                battery: None,
            })
            .unwrap()
        };

        // Switch on and negotiated: hold -> HOLD while held, no monitor toggle.
        let mut menu = build(true, true);
        step(&mut menu, &with_menu(0, 0));
        let down = step(&mut menu, &with_menu(10, MENU));
        assert_eq!(down.forwarded_inputs[LEFT].unwrap().buttons_pressed, 0);
        let dragging = step(&mut menu, &with_menu(10 + HOLD_MS + 5, MENU));
        assert_eq!(
            dragging.forwarded_inputs[LEFT].unwrap().buttons_pressed,
            hold_bit
        );
        let after = step(&mut menu, &with_menu(600, 0));
        assert_eq!(after.forwarded_inputs[LEFT].unwrap().buttons_pressed, 0);
        assert!(!menu.vr_desktop_open);
        // Two quick taps: RESET for 250 ms, again without opening the monitor.
        step(&mut menu, &with_menu(1000, MENU));
        step(&mut menu, &with_menu(1060, 0));
        let second = step(&mut menu, &with_menu(1060 + DOUBLE_GAP_MS / 2, MENU));
        assert_eq!(
            second.forwarded_inputs[LEFT].unwrap().buttons_pressed,
            reset_bit
        );
        let later = step(&mut menu, &with_menu(1500, 0));
        assert_eq!(later.forwarded_inputs[LEFT].unwrap().buttons_pressed, 0);
        assert!(!menu.vr_desktop_open);

        // Switch off: the monitor answers instantly and no bit is ever set.
        let mut menu = build(true, false);
        let out = step(&mut menu, &with_menu(0, MENU));
        assert!(menu.vr_desktop_open);
        assert_eq!(out.forwarded_inputs[LEFT].unwrap().buttons_pressed, 0);

        // Switch on but the PC did not negotiate it: same as off.
        let mut menu = build(false, true);
        let out = step(&mut menu, &with_menu(0, MENU));
        assert!(menu.vr_desktop_open);
        assert_eq!(out.forwarded_inputs[LEFT].unwrap().buttons_pressed, 0);

        // Overlay unsupported (e.g. PC ran with --no-desktop) but SPACE_DRAG_V1 is
        // negotiated and enabled: space drag still works and Menu stays hidden from the game.
        let remote = crate::remote_settings::RemoteSettingsHandle::default();
        remote.begin_streamers(true);
        remote.begin_space_drag(true);
        let desktop = DesktopHandle::default();
        desktop.begin_session(true);
        desktop.set_overlay_available(false);
        let mut menu = MenuOverlay::new(MenuSetup {
            settings: QuestSettings {
                space_drag: true,
                ..QuestSettings::default()
            },
            settings_dir: None,
            links: Some(MenuLinks {
                connection: crate::connection::ConnectionStatusHandle::new(None),
                remote,
                target: crate::connection::ServerTargetHandle::new(None),
                discovery: None,
                video: None,
                desktop: Some(desktop),
            }),
            open_at_start: false,
            battery: None,
        })
        .unwrap();
        step(&mut menu, &with_menu(0, 0));
        let down = step(&mut menu, &with_menu(10, MENU));
        assert_eq!(down.forwarded_inputs[LEFT].unwrap().buttons_pressed, 0);
        let dragging = step(&mut menu, &with_menu(10 + HOLD_MS + 5, MENU));
        assert_eq!(
            dragging.forwarded_inputs[LEFT].unwrap().buttons_pressed,
            hold_bit
        );
        assert!(!menu.vr_desktop_open);
    }

    #[test]
    fn standalone_desktop_anchors_keyboard_below_screen_and_emits_key_events() {
        let desktop = DesktopHandle::default();
        desktop.begin_session(true);
        desktop.set_pointer_available(true);
        desktop.set_keyboard_available(true);
        desktop.set_showing(Some(1));

        let mut menu = MenuOverlay::new(MenuSetup {
            settings: QuestSettings::default(),
            settings_dir: None,
            links: Some(MenuLinks {
                connection: crate::connection::ConnectionStatusHandle::new(None),
                remote: crate::remote_settings::RemoteSettingsHandle::default(),
                target: crate::connection::ServerTargetHandle::new(None),
                discovery: None,
                video: None,
                desktop: Some(desktop.clone()),
            }),
            open_at_start: false,
            battery: None,
        })
        .unwrap();

        let screen_pose = RigidPose {
            position: [0.0, 1.5, -1.5],
            orientation: [0.0, 0.0, 0.0, 1.0],
        };
        let screen_size = [1.6, 0.9];
        let shape = DesktopShape::Quad {
            pose: screen_pose,
            size: screen_size,
        };
        let (kbd_pose, _) = geometry::keyboard_below_desktop(shape, keyboard::KEYBOARD_ASPECT);
        assert!(
            kbd_pose.position[1] < screen_pose.position[1] - screen_size[1] * 0.5,
            "keyboard must sit below the virtual screen bottom edge"
        );

        let aim_at_kbd = RigidPose {
            position: [
                kbd_pose.position[0],
                kbd_pose.position[1] + 0.03,
                kbd_pose.position[2] + 0.5,
            ],
            orientation: [0.0, 0.0, 0.0, 1.0],
        };
        let make_frame = |ms: u64, trigger: f32| OverlayFrameInput {
            display_time: TimestampNs::new(ClockDomain::Headset, ms * 1_000_000),
            reference_space_generation: ReferenceSpaceGeneration::INITIAL,
            focused: true,
            head: Some(RigidPose {
                position: [0.0, 1.6, 0.0],
                orientation: [0.0, 0.0, 0.0, 1.0],
            }),
            aim: [None, Some(aim_at_kbd)],
            inputs: [
                Some(ControllerInputSnapshot::ZERO),
                Some(ControllerInputSnapshot {
                    trigger,
                    ..ControllerInputSnapshot::ZERO
                }),
            ],
            display_refresh: snail_openxr_client::DisplayRefresh::new(72.0, &[72.0]),
            desktop_shape: Some(shape),
            grip: [None; 2],
            goo_available: false,
            opacity_available: true,
        };

        let hover = step(&mut menu, &make_frame(10, 0.0));
        assert_eq!(layers(&hover), [KEYBOARD, BEAM, CURSOR]);
        let press = step(&mut menu, &make_frame(30, 0.85));
        assert!(!press.haptics.is_empty(), "key press gives haptic feedback");
        let down = desktop.take_key_event().expect("key down event queued");
        assert!(down.1, "first event is key down");
        step(&mut menu, &make_frame(60, 0.0));
        let up = desktop.take_key_event().expect("key up event queued");
        assert_eq!(up, (down.0, false));
    }

    #[test]
    fn vrchat_overlay_keyboard_types_blocks_input_and_grabs_together_with_screen() {
        let desktop = DesktopHandle::default();
        desktop.begin_session(true);
        desktop.set_pointer_available(true);
        desktop.set_overlay_available(true);
        desktop.set_keyboard_available(true);

        let mut menu = MenuOverlay::new(MenuSetup {
            settings: QuestSettings::default(),
            settings_dir: None,
            links: Some(MenuLinks {
                connection: crate::connection::ConnectionStatusHandle::new(None),
                remote: crate::remote_settings::RemoteSettingsHandle::default(),
                target: crate::connection::ServerTargetHandle::new(None),
                discovery: None,
                video: None,
                desktop: Some(desktop.clone()),
            }),
            open_at_start: false,
            battery: None,
        })
        .unwrap();

        let make_frame = |ms: u64,
                          left_btn: u16,
                          right_aim: RigidPose,
                          right_trigger: f32,
                          right_grip: f32|
         -> OverlayFrameInput {
            OverlayFrameInput {
                display_time: TimestampNs::new(ClockDomain::Headset, ms * 1_000_000),
                reference_space_generation: ReferenceSpaceGeneration::INITIAL,
                focused: true,
                head: Some(RigidPose {
                    position: [0.0, 1.6, 0.0],
                    orientation: [0.0, 0.0, 0.0, 1.0],
                }),
                aim: [
                    Some(RigidPose {
                        position: [-0.2, 1.2, -0.3],
                        orientation: geometry::yaw_rotation(-core::f32::consts::FRAC_PI_2),
                    }),
                    Some(right_aim),
                ],
                inputs: [
                    Some(ControllerInputSnapshot {
                        buttons_pressed: left_btn,
                        buttons_touched: left_btn,
                        ..ControllerInputSnapshot::ZERO
                    }),
                    Some(ControllerInputSnapshot {
                        trigger: right_trigger,
                        grip: right_grip,
                        ..ControllerInputSnapshot::ZERO
                    }),
                ],
                display_refresh: snail_openxr_client::DisplayRefresh::new(72.0, &[72.0, 90.0]),
                desktop_shape: None,
                grip: [None; 2],
                goo_available: false,
                opacity_available: true,
            }
        };

        let aim_away = RigidPose {
            position: [0.1, 1.5, -0.3],
            orientation: geometry::yaw_rotation(core::f32::consts::FRAC_PI_2),
        };
        // Open in-VR desktop overlay in VRChat with a left Menu tap.
        let opened = step(&mut menu, &make_frame(0, MENU, aim_away, 0.0, 0.0));
        step(&mut menu, &make_frame(60, 0, aim_away, 0.0, 0.0));
        assert!(menu.vr_desktop_open);
        assert_eq!(layers(&opened), [KEYBOARD]);

        // Aim directly at the anchored keyboard inside VRChat.
        let (kbd_pose, _) = geometry::keyboard_below_quad(
            menu.vr_desktop_pose,
            menu.vr_desktop_size,
            keyboard::KEYBOARD_ASPECT,
        );
        let aim_at_kbd = RigidPose {
            position: [
                kbd_pose.position[0],
                kbd_pose.position[1] + 0.03,
                kbd_pose.position[2] + 0.5,
            ],
            orientation: [0.0, 0.0, 0.0, 1.0],
        };
        let hover = step(&mut menu, &make_frame(360, 0, aim_at_kbd, 0.0, 0.0));
        assert_eq!(layers(&hover), [KEYBOARD, BEAM, CURSOR]);
        assert_eq!(
            hover.forwarded_inputs[RIGHT],
            Some(ControllerInputSnapshot::ZERO),
            "aiming at keyboard inside VRChat must block VRChat controller input"
        );

        // Press and release a key inside VRChat.
        let press = step(&mut menu, &make_frame(390, 0, aim_at_kbd, 0.85, 0.0));
        assert_eq!(
            press.forwarded_inputs[RIGHT],
            Some(ControllerInputSnapshot::ZERO)
        );
        let down = desktop.take_key_event().expect("key down in VRChat");
        assert!(down.1);
        step(&mut menu, &make_frame(420, 0, aim_at_kbd, 0.0, 0.0));
        let up = desktop.take_key_event().expect("key up in VRChat");
        assert_eq!(up, (down.0, false));

        // Grabbing the keyboard itself with grip moves screen + keyboard together.
        let screen_before = menu.vr_desktop_pose.position;
        let grab_start = step(&mut menu, &make_frame(460, 0, aim_at_kbd, 0.0, 0.8));
        assert!(menu.vr_desktop_grab.is_some());
        assert_eq!(layers(&grab_start), [KEYBOARD, BEAM]);
        let moved_aim = RigidPose {
            position: [
                aim_at_kbd.position[0] + 0.5,
                aim_at_kbd.position[1],
                aim_at_kbd.position[2],
            ],
            orientation: [0.0, 0.0, 0.0, 1.0],
        };
        let grabbing = step(&mut menu, &make_frame(490, 0, moved_aim, 0.0, 0.8));
        assert!(
            menu.vr_desktop_pose.position[0] > screen_before[0] + 0.25,
            "grabbing the keyboard must move the paired desktop screen with it"
        );
        let kbd_moved = grabbing
            .quads
            .iter()
            .find(|q| q.layer == KEYBOARD)
            .unwrap()
            .pose
            .position;
        assert!(kbd_moved[0] > kbd_pose.position[0] + 0.25);
        step(&mut menu, &make_frame(520, 0, moved_aim, 0.0, 0.0));
        assert!(menu.vr_desktop_grab.is_none());
    }

    /// Aim pose pointing straight at `target` from `distance` metres along +Z of
    /// `quad_pose` (so the ray hits the front face head-on).
    fn aim_at_point(quad_pose: RigidPose, target: [f32; 3], distance: f32) -> RigidPose {
        let normal = geometry::rotate(quad_pose.orientation, [0.0, 0.0, 1.0]);
        RigidPose {
            position: geometry::add(target, geometry::scale(normal, distance)),
            orientation: quad_pose.orientation,
        }
    }

    /// World position of a keyboard pixel `(px, py)` on `(kbd_pose, kbd_size)`.
    fn kbd_pixel_world(kbd_pose: RigidPose, kbd_size: [f32; 2], px: f32, py: f32) -> [f32; 3] {
        let lx = (px / keyboard::KEYBOARD_WIDTH as f32 - 0.5) * kbd_size[0];
        let ly = (0.5 - py / keyboard::KEYBOARD_HEIGHT as f32) * kbd_size[1];
        geometry::add(
            kbd_pose.position,
            geometry::rotate(kbd_pose.orientation, [lx, ly, 0.0]),
        )
    }

    /// Menu wired to a desktop session showing monitor 1 with `POINTER_V1`.
    fn desktop_menu() -> (MenuOverlay, DesktopHandle) {
        let desktop = DesktopHandle::default();
        desktop.begin_session(true);
        desktop.set_pointer_available(true);
        desktop.set_showing(Some(1));
        let menu = MenuOverlay::new(MenuSetup {
            settings: QuestSettings::default(),
            settings_dir: None,
            links: Some(MenuLinks {
                connection: crate::connection::ConnectionStatusHandle::new(None),
                remote: crate::remote_settings::RemoteSettingsHandle::default(),
                target: crate::connection::ServerTargetHandle::new(None),
                discovery: None,
                video: None,
                desktop: Some(desktop.clone()),
            }),
            open_at_start: false,
            battery: None,
        })
        .unwrap();
        (menu, desktop)
    }

    #[derive(Clone, Copy, Debug, PartialEq)]
    enum DesktopEvent {
        Motion(f32),
        Button(PointerButtonId, bool),
    }

    /// One frame with the right laser yawed `deg` degrees off the screen
    /// centre; returns what the PC receives, motion first (as `network.rs`
    /// sends it), and the number of haptic pulses.
    fn desktop_step(
        menu: &mut MenuOverlay,
        desktop: &DesktopHandle,
        ms: u64,
        deg: f32,
        trigger: f32,
    ) -> (Vec<DesktopEvent>, usize) {
        let shape = DesktopShape::Quad {
            pose: RigidPose {
                position: [0.0, 1.5, -1.5],
                orientation: [0.0, 0.0, 0.0, 1.0],
            },
            size: [1.6, 0.9],
        };
        let frame = OverlayFrameInput {
            display_time: TimestampNs::new(ClockDomain::Headset, ms * 1_000_000),
            reference_space_generation: ReferenceSpaceGeneration::INITIAL,
            focused: true,
            head: Some(RigidPose {
                position: [0.0, 1.6, 0.0],
                orientation: [0.0, 0.0, 0.0, 1.0],
            }),
            aim: [
                None,
                Some(RigidPose {
                    position: [0.0, 1.5, 0.0],
                    orientation: geometry::yaw_rotation(-deg.to_radians()),
                }),
            ],
            inputs: [
                Some(ControllerInputSnapshot::ZERO),
                Some(ControllerInputSnapshot {
                    trigger,
                    ..ControllerInputSnapshot::ZERO
                }),
            ],
            display_refresh: snail_openxr_client::DisplayRefresh::new(72.0, &[72.0]),
            desktop_shape: Some(shape),
            grip: [None; 2],
            goo_available: false,
            opacity_available: true,
        };
        let haptics = step(menu, &frame).haptics.len();
        let mut events = Vec::new();
        if let Some((_, u, _)) = desktop.take_pointer_motion() {
            events.push(DesktopEvent::Motion(u));
        }
        while let Some((button, pressed)) = desktop.take_pointer_button() {
            events.push(DesktopEvent::Button(button, pressed));
        }
        (events, haptics)
    }

    #[test]
    fn a_jerky_laser_click_reaches_the_pc_as_a_clean_click() {
        let (mut menu, desktop) = desktop_menu();
        let mut ms = 0;
        let mut events = Vec::new();
        let mut haptics = 0;
        let mut run = |deg: f32, trigger: f32, events: &mut Vec<DesktopEvent>| {
            let (new, pulses) = desktop_step(&mut menu, &desktop, ms, deg, trigger);
            events.extend(new);
            haptics += pulses;
            ms += 14;
        };
        for _ in 0..10 {
            run(5.0, 0.0, &mut events);
        }
        let aimed = events.clone();
        assert!(matches!(aimed.last(), Some(DesktopEvent::Motion(u)) if *u > 0.55));
        events.clear();
        // The pull jerks the laser 1.5° and lasts ~0.1 s.
        for (deg, trigger) in [
            (5.5, 0.2),
            (6.0, 0.45),
            (6.5, 0.8),
            (6.5, 0.9),
            (6.5, 0.9),
            (6.5, 0.9),
            (6.2, 0.3),
            (6.0, 0.0),
        ] {
            run(deg, trigger, &mut events);
        }
        assert_eq!(
            events,
            vec![
                DesktopEvent::Button(PointerButtonId::Left, true),
                DesktopEvent::Button(PointerButtonId::Left, false),
            ],
            "a click without motion in between"
        );

        // Holding past HOLD_TO_DRAG selects: press, then motion, then release.
        events.clear();
        run(6.0, 0.9, &mut events);
        for k in 0..30 {
            run(6.0 + k as f32 * 0.05, 0.9, &mut events);
        }
        run(7.5, 0.0, &mut events);
        assert_eq!(haptics, 1, "one light tick when the drag starts");
        assert_eq!(
            events.first(),
            Some(&DesktopEvent::Button(PointerButtonId::Left, true))
        );
        assert_eq!(
            events.last(),
            Some(&DesktopEvent::Button(PointerButtonId::Left, false))
        );
        assert!(events
            .iter()
            .any(|e| matches!(e, DesktopEvent::Motion(_))));
    }

    #[test]
    fn aim_filter_and_click_stabilizer_work_together() {
        let (mut menu, desktop) = desktop_menu();
        let mut ms = 0_u64;
        let tau = core::f32::consts::TAU;

        // 1. Settle with realistic hand tremor for 0.5 s.
        for _ in 0..36 {
            let t = ms as f32 * 1e-3;
            let deg = 3.0 + 0.12 * (tau * 6.5 * t).sin() + 0.08 * (tau * 10.2 * t).sin();
            desktop_step(&mut menu, &desktop, ms, deg, 0.0);
            ms += 14;
        }

        // 2. Short jerky double-click amidst tremor -> 4 button events, zero motion between them.
        let mut events = Vec::new();
        for _ in 0..2 {
            for (jerk, trigger) in [
                (0.3, 0.25),
                (0.7, 0.45),
                (1.1, 0.8),
                (1.1, 0.9),
                (1.1, 0.9),
                (0.7, 0.3),
                (0.2, 0.0),
            ] {
                let t = ms as f32 * 1e-3;
                let tremor = 0.1 * (tau * 7.5 * t).sin();
                let (new, _) = desktop_step(&mut menu, &desktop, ms, 3.0 + jerk + tremor, trigger);
                events.extend(new);
                ms += 14;
            }
            let (new, _) = desktop_step(&mut menu, &desktop, ms, 3.2, 0.0);
            events.extend(new);
            ms += 14;
        }
        let buttons: Vec<_> = events
            .iter()
            .filter(|e| matches!(e, DesktopEvent::Button(PointerButtonId::Left, _)))
            .collect();
        assert_eq!(buttons.len(), 4, "{events:?}");
        assert!(
            events
                .iter()
                .all(|e| !matches!(e, DesktopEvent::Motion(_))),
            "double-click with tremor must stay on one pixel: {events:?}"
        );

        // 3. Hold to drag -> press, then motion, then release.
        events.clear();
        for k in 0..30 {
            let (new, _) = desktop_step(&mut menu, &desktop, ms, 3.2 + k as f32 * 0.08, 0.9);
            events.extend(new);
            ms += 14;
        }
        let (new, _) = desktop_step(&mut menu, &desktop, ms, 5.6, 0.0);
        events.extend(new);
        assert_eq!(
            events.first(),
            Some(&DesktopEvent::Button(PointerButtonId::Left, true))
        );
        assert_eq!(
            events.last(),
            Some(&DesktopEvent::Button(PointerButtonId::Left, false))
        );
        assert!(events.iter().any(|e| matches!(e, DesktopEvent::Motion(_))));
    }

    #[test]
    fn vr_desktop_edge_click_completes_when_jerk_leaves_screen_and_blocks_vrchat() {
        let desktop = DesktopHandle::default();
        desktop.begin_session(true);
        desktop.set_overlay_available(true);
        desktop.set_pointer_available(true);
        let mut menu = MenuOverlay::new(MenuSetup {
            settings: QuestSettings::default(),
            settings_dir: None,
            links: Some(MenuLinks {
                connection: crate::connection::ConnectionStatusHandle::new(None),
                remote: crate::remote_settings::RemoteSettingsHandle::default(),
                target: crate::connection::ServerTargetHandle::new(None),
                discovery: None,
                video: None,
                desktop: Some(desktop.clone()),
            }),
            open_at_start: false,
            battery: None,
        })
        .unwrap();

        let make_frame = |ms: u64, yaw_deg: f32, trigger: f32| OverlayFrameInput {
            display_time: TimestampNs::new(ClockDomain::Headset, ms * 1_000_000),
            reference_space_generation: ReferenceSpaceGeneration::INITIAL,
            focused: true,
            head: Some(RigidPose::IDENTITY),
            aim: [
                None,
                Some(RigidPose {
                    position: [0.0, 0.0, 0.0],
                    orientation: geometry::yaw_rotation(-yaw_deg.to_radians()),
                }),
            ],
            inputs: [
                None,
                Some(ControllerInputSnapshot {
                    trigger,
                    ..ControllerInputSnapshot::ZERO
                }),
            ],
            display_refresh: snail_openxr_client::DisplayRefresh::new(72.0, &[72.0]),
            desktop_shape: None,
            grip: [None; 2],
            goo_available: false,
            opacity_available: true,
        };

        menu.open_vr_desktop(&make_frame(0, 0.0, 0.0), &mut OverlayFrameOutput::default());
        // Screen sits at z = -1.35 m with width = 1.4 m -> right edge is at atan(0.7/1.35) ≈ 27.4°.
        // Aim just inside the right edge (26.0°), then jerk off-screen (29.0°) as trigger pulls.
        let mut ms = 14_u64;
        for _ in 0..5 {
            step(&mut menu, &make_frame(ms, 26.0, 0.0));
            ms += 14;
        }
        let _ = desktop.take_pointer_motion();
        while desktop.take_pointer_button().is_some() {}

        let mut events = Vec::new();
        for (deg, trigger) in [
            (26.5, 0.25),
            (29.0, 0.45),
            (29.5, 0.85),
            (29.5, 0.90),
            (29.0, 0.20),
            (28.5, 0.0),
        ] {
            let out = step(&mut menu, &make_frame(ms, deg, trigger));
            if trigger >= 0.2 {
                assert_eq!(
                    out.forwarded_inputs[RIGHT],
                    Some(ControllerInputSnapshot::ZERO),
                    "trigger during edge click must not leak to VRChat (deg={deg}, trigger={trigger})"
                );
            }
            if let Some((_, u, _)) = desktop.take_pointer_motion() {
                events.push(DesktopEvent::Motion(u));
            }
            while let Some((b, p)) = desktop.take_pointer_button() {
                events.push(DesktopEvent::Button(b, p));
            }
            ms += 14;
        }
        assert_eq!(
            events,
            vec![
                DesktopEvent::Button(PointerButtonId::Left, true),
                DesktopEvent::Button(PointerButtonId::Left, false),
            ],
            "edge click must complete cleanly even when jerk leaves the screen"
        );
    }

    #[test]
    fn hand_switch_does_not_spuriously_prearm_cursor() {
        let (mut menu, desktop) = desktop_menu();
        let shape = DesktopShape::Quad {
            pose: RigidPose {
                position: [0.0, 1.5, -1.5],
                orientation: [0.0, 0.0, 0.0, 1.0],
            },
            size: [1.6, 0.9],
        };
        let two_hand_frame = |ms: u64, left_deg: f32, left_trigger: f32| OverlayFrameInput {
            display_time: TimestampNs::new(ClockDomain::Headset, ms * 1_000_000),
            reference_space_generation: ReferenceSpaceGeneration::INITIAL,
            focused: true,
            head: Some(RigidPose {
                position: [0.0, 1.6, 0.0],
                orientation: [0.0, 0.0, 0.0, 1.0],
            }),
            aim: [
                Some(RigidPose {
                    position: [0.0, 1.5, 0.0],
                    orientation: geometry::yaw_rotation(-left_deg.to_radians()),
                }),
                Some(RigidPose {
                    position: [0.0, 1.5, 0.0],
                    orientation: [0.0, 0.0, 0.0, 1.0],
                }),
            ],
            inputs: [
                Some(ControllerInputSnapshot {
                    trigger: left_trigger,
                    ..ControllerInputSnapshot::ZERO
                }),
                Some(ControllerInputSnapshot::ZERO),
            ],
            display_refresh: snail_openxr_client::DisplayRefresh::new(72.0, &[72.0]),
            desktop_shape: Some(shape),
            grip: [None; 2],
            goo_available: false,
            opacity_available: true,
        };

        // Start pointing with right hand, then pull left trigger (0.8) to switch hands.
        step(&mut menu, &two_hand_frame(0, 0.0, 0.0));
        let _ = desktop.take_pointer_motion();
        step(&mut menu, &two_hand_frame(14, 0.0, 0.8));
        let _ = desktop.take_pointer_motion();
        // While wait_release is active (still holding 0.7), moving left hand must move cursor
        // immediately rather than freezing for 150 ms in PreArm.
        step(&mut menu, &two_hand_frame(28, 3.0, 0.7));
        assert!(
            desktop.take_pointer_motion().is_some(),
            "cursor must not freeze in PreArm while waiting for hand-switch release"
        );
    }

    #[test]
    fn keyboard_hide_fades_releases_mods_shows_bubble_and_tap_restores() {
        let desktop = DesktopHandle::default();
        desktop.begin_session(true);
        desktop.set_pointer_available(true);
        desktop.set_keyboard_available(true);
        desktop.set_showing(Some(1));

        let mut menu = MenuOverlay::new(MenuSetup {
            settings: QuestSettings::default(),
            settings_dir: None,
            links: Some(MenuLinks {
                connection: crate::connection::ConnectionStatusHandle::new(None),
                remote: crate::remote_settings::RemoteSettingsHandle::default(),
                target: crate::connection::ServerTargetHandle::new(None),
                discovery: None,
                video: None,
                desktop: Some(desktop.clone()),
            }),
            open_at_start: false,
            battery: None,
        })
        .unwrap();

        let screen_pose = RigidPose {
            position: [0.0, 1.5, -1.5],
            orientation: [0.0, 0.0, 0.0, 1.0],
        };
        let screen_size = [1.6, 0.9];
        let shape = DesktopShape::Quad {
            pose: screen_pose,
            size: screen_size,
        };
        let anchor = KeyboardAnchor::below_desktop(shape);
        let layout = keyboard::build_layout();
        let ctrl_c = layout
            .iter()
            .find(|k| {
                matches!(
                    k.kind,
                    keyboard::KeyKind::StickyModifier {
                        code: keyboard::KEY_LEFTCTRL,
                        ..
                    }
                )
            })
            .unwrap()
            .rect
            .center();
        let hide_c = layout
            .iter()
            .find(|k| matches!(k.kind, keyboard::KeyKind::Hide))
            .unwrap()
            .rect
            .center();

        let aim_ctrl = aim_at_point(
            anchor.kbd_pose,
            kbd_pixel_world(anchor.kbd_pose, anchor.kbd_size, ctrl_c.x, ctrl_c.y),
            0.5,
        );
        let aim_hide = aim_at_point(
            anchor.kbd_pose,
            kbd_pixel_world(anchor.kbd_pose, anchor.kbd_size, hide_c.x, hide_c.y),
            0.5,
        );
        let aim_bubble = aim_at_point(anchor.bubble_pose, anchor.bubble_pose.position, 0.5);

        let frame = |ms: u64, right_aim: RigidPose, trigger: f32| OverlayFrameInput {
            display_time: TimestampNs::new(ClockDomain::Headset, ms * 1_000_000),
            reference_space_generation: ReferenceSpaceGeneration::INITIAL,
            focused: true,
            head: Some(RigidPose {
                position: [0.0, 1.6, 0.0],
                orientation: [0.0, 0.0, 0.0, 1.0],
            }),
            aim: [None, Some(right_aim)],
            inputs: [
                Some(ControllerInputSnapshot::ZERO),
                Some(ControllerInputSnapshot {
                    trigger,
                    ..ControllerInputSnapshot::ZERO
                }),
            ],
            display_refresh: snail_openxr_client::DisplayRefresh::new(72.0, &[72.0]),
            desktop_shape: Some(shape),
            grip: [None; 2],
            goo_available: false,
            opacity_available: true,
        };

        // Latch Ctrl, then click Hide -> Ctrl must be released immediately.
        step(&mut menu, &frame(10, aim_ctrl, 0.9));
        assert_eq!(desktop.take_key_event(), Some((keyboard::KEY_LEFTCTRL, true)));
        step(&mut menu, &frame(30, aim_ctrl, 0.0));
        step(&mut menu, &frame(50, aim_hide, 0.9));
        assert_eq!(
            desktop.take_key_event(),
            Some((keyboard::KEY_LEFTCTRL, false)),
            "Hide must release latched modifiers"
        );
        step(&mut menu, &frame(70, aim_hide, 0.0));

        // During fade-out (~110 ms): keyboard opacity < 1, no key input accepted,
        // and no extra keyboard visual requests during the fade.
        let visual_after_hide = menu.last_keyboard_visual;
        let fading = step(&mut menu, &frame(150, aim_ctrl, 0.9));
        let kbd_quad = fading.quads.iter().find(|q| q.layer == KEYBOARD).unwrap();
        assert!(kbd_quad.opacity < 1.0 && kbd_quad.opacity > 0.0);
        assert!(desktop.take_key_event().is_none(), "no key events during fade");
        assert_eq!(menu.last_keyboard_visual, visual_after_hide);

        // After > 220 ms: keyboard gone, KEYBOARD_BUBBLE appears.
        let mut ms = 200;
        let hidden = loop {
            let out = step(&mut menu, &frame(ms, aim_bubble, 0.0));
            if out.quads.iter().any(|q| q.layer == KEYBOARD_BUBBLE) {
                break out;
            }
            ms += 40;
            assert!(ms < 600, "bubble never appeared");
        };
        assert!(!hidden.quads.iter().any(|q| q.layer == KEYBOARD));
        assert!(hidden.quads.iter().any(|q| q.layer == KEYBOARD_BUBBLE));

        // Tap bubble -> haptic + fade back in -> KEYBOARD opaque again.
        let tap = step(&mut menu, &frame(ms + 20, aim_bubble, 0.9));
        assert!(!tap.haptics.is_empty(), "tapping bubble gives haptic pulse");
        let rising = step(&mut menu, &frame(ms + 80, aim_bubble, 0.0));
        let kbd_in = rising.quads.iter().find(|q| q.layer == KEYBOARD).unwrap();
        assert!(kbd_in.opacity > 0.0 && kbd_in.opacity < 1.0);

        let mut t = ms + 120;
        let restored = loop {
            let out = step(&mut menu, &frame(t, aim_bubble, 0.0));
            if let Some(q) = out.quads.iter().find(|q| q.layer == KEYBOARD) {
                if (q.opacity - 1.0).abs() < 1e-4 {
                    break out;
                }
            }
            t += 40;
            assert!(t < ms + 700, "keyboard never finished restoring");
        };
        assert!(!restored.quads.iter().any(|q| q.layer == KEYBOARD_BUBBLE));
    }

    #[test]
    fn vrchat_bubble_blocks_input_follows_screen_and_grabs_screen() {
        let desktop = DesktopHandle::default();
        desktop.begin_session(true);
        desktop.set_pointer_available(true);
        desktop.set_overlay_available(true);
        desktop.set_keyboard_available(true);

        let mut menu = MenuOverlay::new(MenuSetup {
            settings: QuestSettings::default(),
            settings_dir: None,
            links: Some(MenuLinks {
                connection: crate::connection::ConnectionStatusHandle::new(None),
                remote: crate::remote_settings::RemoteSettingsHandle::default(),
                target: crate::connection::ServerTargetHandle::new(None),
                discovery: None,
                video: None,
                desktop: Some(desktop.clone()),
            }),
            open_at_start: false,
            battery: None,
        })
        .unwrap();

        let aim_away = RigidPose {
            position: [0.1, 1.5, -0.3],
            orientation: geometry::yaw_rotation(core::f32::consts::FRAC_PI_2),
        };
        let make_frame = |ms: u64, left_btn: u16, right_aim: RigidPose, right_grip: f32| {
            OverlayFrameInput {
                display_time: TimestampNs::new(ClockDomain::Headset, ms * 1_000_000),
                reference_space_generation: ReferenceSpaceGeneration::INITIAL,
                focused: true,
                head: Some(RigidPose {
                    position: [0.0, 1.6, 0.0],
                    orientation: [0.0, 0.0, 0.0, 1.0],
                }),
                aim: [Some(aim_away), Some(right_aim)],
                inputs: [
                    Some(ControllerInputSnapshot {
                        buttons_pressed: left_btn,
                        buttons_touched: left_btn,
                        ..ControllerInputSnapshot::ZERO
                    }),
                    Some(ControllerInputSnapshot {
                        grip: right_grip,
                        ..ControllerInputSnapshot::ZERO
                    }),
                ],
                display_refresh: snail_openxr_client::DisplayRefresh::new(72.0, &[72.0]),
                desktop_shape: None,
                grip: [None; 2],
                goo_available: false,
                opacity_available: true,
            }
        };

        // Open VR desktop with a Menu tap, then collapse keyboard to bubble.
        step(&mut menu, &make_frame(0, MENU, aim_away, 0.0));
        step(&mut menu, &make_frame(60, 0, aim_away, 0.0));
        assert!(menu.vr_desktop_open);

        menu.begin_hide_keyboard();
        let mut ms = 360;
        for _ in 0..8 {
            step(&mut menu, &make_frame(ms, 0, aim_away, 0.0));
            ms += 40;
        }
        assert!(menu.keyboard_presence.is_hidden());

        // Aim at bubble inside VRChat -> blocks right hand input and renders bubble + beam + cursor.
        let anchor = KeyboardAnchor::below_quad(menu.vr_desktop_pose, menu.vr_desktop_size);
        let aim_bubble = aim_at_point(anchor.bubble_pose, anchor.bubble_pose.position, 0.5);
        let hovered = step(&mut menu, &make_frame(ms, 0, aim_bubble, 0.0));
        assert_eq!(layers(&hovered), [KEYBOARD_BUBBLE, BEAM, CURSOR]);
        assert_eq!(
            hovered.forwarded_inputs[RIGHT],
            Some(ControllerInputSnapshot::ZERO),
            "aiming at bubble in VRChat must block VRChat input"
        );

        // Grip over bubble grabs and moves screen + bubble together.
        let screen_before = menu.vr_desktop_pose.position;
        let bubble_before = hovered
            .quads
            .iter()
            .find(|q| q.layer == KEYBOARD_BUBBLE)
            .unwrap()
            .pose
            .position;
        ms += 20;
        let grab_start = step(&mut menu, &make_frame(ms, 0, aim_bubble, 0.85));
        assert!(menu.vr_desktop_grab.is_some());
        assert_eq!(layers(&grab_start), [KEYBOARD_BUBBLE, BEAM]);
        let moved_aim = RigidPose {
            position: [
                aim_bubble.position[0] + 0.5,
                aim_bubble.position[1],
                aim_bubble.position[2],
            ],
            orientation: aim_bubble.orientation,
        };
        ms += 20;
        let grabbing = step(&mut menu, &make_frame(ms, 0, moved_aim, 0.85));
        assert!(menu.vr_desktop_pose.position[0] > screen_before[0] + 0.25);
        let bubble_after = grabbing
            .quads
            .iter()
            .find(|q| q.layer == KEYBOARD_BUBBLE)
            .unwrap()
            .pose
            .position;
        assert!(
            bubble_after[0] > bubble_before[0] + 0.25,
            "bubble must follow grabbed screen"
        );
    }

    #[test]
    fn two_hands_type_without_losing_first_press_emit_two_lasers_and_preserve_mouse() {
        let desktop = DesktopHandle::default();
        desktop.begin_session(true);
        desktop.set_pointer_available(true);
        desktop.set_keyboard_available(true);
        desktop.set_showing(Some(1));

        let mut menu = MenuOverlay::new(MenuSetup {
            settings: QuestSettings::default(),
            settings_dir: None,
            links: Some(MenuLinks {
                connection: crate::connection::ConnectionStatusHandle::new(None),
                remote: crate::remote_settings::RemoteSettingsHandle::default(),
                target: crate::connection::ServerTargetHandle::new(None),
                discovery: None,
                video: None,
                desktop: Some(desktop.clone()),
            }),
            open_at_start: false,
            battery: None,
        })
        .unwrap();

        let screen_pose = RigidPose {
            position: [0.0, 1.5, -1.5],
            orientation: [0.0, 0.0, 0.0, 1.0],
        };
        let screen_size = [1.6, 0.9];
        let shape = DesktopShape::Quad {
            pose: screen_pose,
            size: screen_size,
        };
        let anchor = KeyboardAnchor::below_desktop(shape);
        let layout = keyboard::build_layout();
        let h_c = layout
            .iter()
            .find(|k| matches!(k.kind, keyboard::KeyKind::Normal(keyboard::KEY_H)))
            .unwrap()
            .rect
            .center();
        let i_c = layout
            .iter()
            .find(|k| matches!(k.kind, keyboard::KeyKind::Normal(keyboard::KEY_I)))
            .unwrap()
            .rect
            .center();

        let aim_h = aim_at_point(
            anchor.kbd_pose,
            kbd_pixel_world(anchor.kbd_pose, anchor.kbd_size, h_c.x, h_c.y),
            0.5,
        );
        let aim_i = aim_at_point(
            anchor.kbd_pose,
            kbd_pixel_world(anchor.kbd_pose, anchor.kbd_size, i_c.x, i_c.y),
            0.5,
        );
        let aim_screen = aim_at_point(screen_pose, screen_pose.position, 0.5);

        let frame = |ms: u64,
                     left_aim: RigidPose,
                     left_trig: f32,
                     right_aim: RigidPose,
                     right_trig: f32| OverlayFrameInput {
            display_time: TimestampNs::new(ClockDomain::Headset, ms * 1_000_000),
            reference_space_generation: ReferenceSpaceGeneration::INITIAL,
            focused: true,
            head: Some(RigidPose {
                position: [0.0, 1.6, 0.0],
                orientation: [0.0, 0.0, 0.0, 1.0],
            }),
            aim: [Some(left_aim), Some(right_aim)],
            inputs: [
                Some(ControllerInputSnapshot {
                    trigger: left_trig,
                    ..ControllerInputSnapshot::ZERO
                }),
                Some(ControllerInputSnapshot {
                    trigger: right_trig,
                    ..ControllerInputSnapshot::ZERO
                }),
            ],
            display_refresh: snail_openxr_client::DisplayRefresh::new(72.0, &[72.0]),
            desktop_shape: Some(shape),
            grip: [None; 2],
            goo_available: false,
            opacity_available: true,
        };

        // 1. Both hands on keyboard -> [KEYBOARD, BEAM, BEAM_2, CURSOR, CURSOR_2].
        let both_hover = step(&mut menu, &frame(10, aim_i, 0.0, aim_h, 0.0));
        assert_eq!(
            layers(&both_hover),
            [KEYBOARD, BEAM, BEAM_2, CURSOR, CURSOR_2]
        );

        // 2. Regression test: right presses H, releases; left presses I immediately ->
        //    H↓ H↑ I↓ I↑ without losing I, and right stays hovered.
        step(&mut menu, &frame(20, aim_i, 0.0, aim_h, 0.9));
        step(&mut menu, &frame(30, aim_i, 0.0, aim_h, 0.0));
        step(&mut menu, &frame(40, aim_i, 0.9, aim_h, 0.0));
        step(&mut menu, &frame(50, aim_i, 0.0, aim_h, 0.0));

        let mut keys = Vec::new();
        while let Some(ev) = desktop.take_key_event() {
            keys.push(ev);
        }
        assert_eq!(
            keys,
            vec![
                (keyboard::KEY_H, true),
                (keyboard::KEY_H, false),
                (keyboard::KEY_I, true),
                (keyboard::KEY_I, false),
            ]
        );
        assert!(
            menu.keyboard.visual_state().hovered[RIGHT].is_some(),
            "right hand keeps hover while left types"
        );

        // 3. Mouse rule: right on keyboard, left on screen -> left owns mouse,
        //    pulling right trigger on keyboard must NOT steal mouse from left.
        step(&mut menu, &frame(60, aim_screen, 0.0, aim_h, 0.0));
        assert_eq!(menu.pointer.hand(), LEFT);
        step(&mut menu, &frame(70, aim_screen, 0.9, aim_h, 0.0));
        assert!(menu.desktop_left, "left clicks/drags mouse on screen");
        step(&mut menu, &frame(80, aim_screen, 0.9, aim_h, 0.9));
        assert_eq!(
            menu.pointer.hand(),
            LEFT,
            "right typing on keyboard must not steal mouse from left"
        );
        assert!(menu.desktop_left, "left mouse drag stays alive");
        assert_eq!(desktop.take_key_event(), Some((keyboard::KEY_H, true)));
    }

    #[test]
    fn vrchat_two_hands_block_each_hand_independently() {
        let desktop = DesktopHandle::default();
        desktop.begin_session(true);
        desktop.set_pointer_available(true);
        desktop.set_overlay_available(true);
        desktop.set_keyboard_available(true);

        let mut menu = MenuOverlay::new(MenuSetup {
            settings: QuestSettings::default(),
            settings_dir: None,
            links: Some(MenuLinks {
                connection: crate::connection::ConnectionStatusHandle::new(None),
                remote: crate::remote_settings::RemoteSettingsHandle::default(),
                target: crate::connection::ServerTargetHandle::new(None),
                discovery: None,
                video: None,
                desktop: Some(desktop.clone()),
            }),
            open_at_start: false,
            battery: None,
        })
        .unwrap();

        let aim_away = RigidPose {
            position: [0.1, 1.5, -0.3],
            orientation: geometry::yaw_rotation(core::f32::consts::FRAC_PI_2),
        };
        let make_frame = |ms: u64,
                          left_btn: u16,
                          left_aim: RigidPose,
                          right_aim: RigidPose,
                          left_trig: f32,
                          right_trig: f32| OverlayFrameInput {
            display_time: TimestampNs::new(ClockDomain::Headset, ms * 1_000_000),
            reference_space_generation: ReferenceSpaceGeneration::INITIAL,
            focused: true,
            head: Some(RigidPose {
                position: [0.0, 1.6, 0.0],
                orientation: [0.0, 0.0, 0.0, 1.0],
            }),
            aim: [Some(left_aim), Some(right_aim)],
            inputs: [
                Some(ControllerInputSnapshot {
                    buttons_pressed: left_btn,
                    buttons_touched: left_btn,
                    trigger: left_trig,
                    ..ControllerInputSnapshot::ZERO
                }),
                Some(ControllerInputSnapshot {
                    trigger: right_trig,
                    ..ControllerInputSnapshot::ZERO
                }),
            ],
            display_refresh: snail_openxr_client::DisplayRefresh::new(72.0, &[72.0]),
            desktop_shape: None,
            grip: [None; 2],
            goo_available: false,
            opacity_available: true,
        };

        // Open VR desktop.
        step(
            &mut menu,
            &make_frame(0, MENU, aim_away, aim_away, 0.0, 0.0),
        );
        step(&mut menu, &make_frame(60, 0, aim_away, aim_away, 0.0, 0.0));
        assert!(menu.vr_desktop_open);

        let anchor = KeyboardAnchor::below_quad(menu.vr_desktop_pose, menu.vr_desktop_size);
        let aim_kbd = aim_at_point(anchor.kbd_pose, anchor.kbd_pose.position, 0.5);

        // Both hands on keyboard -> both blocked, both beams/cursors shown.
        let both = step(&mut menu, &make_frame(360, 0, aim_kbd, aim_kbd, 0.0, 0.0));
        assert_eq!(layers(&both), [KEYBOARD, BEAM, BEAM_2, CURSOR, CURSOR_2]);
        assert_eq!(both.forwarded_inputs[LEFT], Some(ControllerInputSnapshot::ZERO));
        assert_eq!(both.forwarded_inputs[RIGHT], Some(ControllerInputSnapshot::ZERO));

        // Left on keyboard, right away -> only left blocked; right trigger passes through.
        let one = step(&mut menu, &make_frame(400, 0, aim_kbd, aim_away, 0.0, 0.8));
        assert_eq!(one.forwarded_inputs[LEFT], Some(ControllerInputSnapshot::ZERO));
        assert_eq!(one.forwarded_inputs[RIGHT].unwrap().trigger, 0.8);
    }

    #[test]
    fn a_trembling_hand_sends_a_steadier_desktop_cursor() {
        let desktop = DesktopHandle::default();
        desktop.begin_session(true);
        desktop.set_pointer_available(true);
        desktop.set_showing(Some(1));
        let mut menu = MenuOverlay::new(MenuSetup {
            settings: QuestSettings::default(),
            settings_dir: None,
            links: Some(MenuLinks {
                connection: crate::connection::ConnectionStatusHandle::new(None),
                remote: crate::remote_settings::RemoteSettingsHandle::default(),
                target: crate::connection::ServerTargetHandle::new(None),
                discovery: None,
                video: None,
                desktop: Some(desktop.clone()),
            }),
            open_at_start: false,
            battery: None,
        })
        .unwrap();
        let shape = DesktopShape::Quad {
            pose: RigidPose {
                position: [0.0, 1.5, -1.5],
                orientation: [0.0, 0.0, 0.0, 1.0],
            },
            size: [1.6, 0.9],
        };
        // Where a yaw of `deg` lands on the screen (u), without smoothing.
        let raw_u = |deg: f32| 0.5 + 1.5 * deg.to_radians().tan() / 1.6;
        let tau = core::f32::consts::TAU;
        let (mut raw_dev, mut sent_dev) = (Vec::new(), Vec::new());
        let mut sent_u = raw_u(5.0);
        for k in 0..288_u64 {
            let t = k as f32 / 72.0;
            let deg = 5.0
                + 0.12 * (tau * 6.3 * t).sin()
                + 0.09 * (tau * 9.1 * t + 1.0).sin()
                + 0.07 * (tau * 11.7 * t + 2.0).sin();
            let frame = OverlayFrameInput {
                display_time: TimestampNs::new(ClockDomain::Headset, k * 1_000_000_000 / 72),
                reference_space_generation: ReferenceSpaceGeneration::INITIAL,
                focused: true,
                head: Some(RigidPose {
                    position: [0.0, 1.6, 0.0],
                    orientation: [0.0, 0.0, 0.0, 1.0],
                }),
                aim: [
                    None,
                    Some(RigidPose {
                        position: [0.0, 1.5, 0.0],
                        orientation: geometry::yaw_rotation(-deg.to_radians()),
                    }),
                ],
                inputs: [Some(ControllerInputSnapshot::ZERO); 2],
                display_refresh: snail_openxr_client::DisplayRefresh::new(72.0, &[72.0]),
                desktop_shape: Some(shape),
                grip: [None; 2],
                goo_available: false,
                opacity_available: true,
            };
            step(&mut menu, &frame);
            if let Some((_, u, _)) = desktop.take_pointer_motion() {
                sent_u = u;
            }
            if t > 1.0 {
                raw_dev.push(raw_u(deg) - raw_u(5.0));
                sent_dev.push(sent_u - raw_u(5.0));
            }
        }
        let rms = |v: &[f32]| (v.iter().map(|x| x * x).sum::<f32>() / v.len() as f32).sqrt();
        let ratio = rms(&sent_dev) / rms(&raw_dev);
        assert!(ratio <= 0.5, "cursor kept {:.0} % of the tremor", ratio * 100.0);
    }
}
