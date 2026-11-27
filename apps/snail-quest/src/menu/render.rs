//! Menu rendering thread.
//!
//! A full repaint of the 1280×800 panel takes a few milliseconds of CPU, too
//! much for the XR thread. This thread owns the `snail_ui::Panel`, runs the
//! screen for every pointer change the XR thread sends, and publishes a new
//! [`OverlayImage`] only when pixels changed. The XR thread never waits for
//! it: it reads the latest image with `try_lock` and uploads it when its
//! revision moved.
//!
//! It also paints the hold-B progress ring, keeps the model in step with
//! the network worker, LAN discovery and the PC's settings, sends the user's
//! setting edits, switches PCs and saves menu preferences.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use snail_openxr_client::{DisplayRefresh, OverlayImage};
use snail_protocol::{SettingId, SettingValue};
use snail_ui::{
    Align, Appearance, Canvas, Color, Fonts, FrameOutcome, Panel, Point, PointerInput, Rect,
    TextStyle, Theme, Weight,
};

use super::battery::BatterySource;
use super::model::{
    rates, ConnectRequest, MenuModel, ScreenActions, StatsSample, StatsView, Tab, LANGUAGES,
};
use super::rocio::{self, AtlasLayout, Bubble};
use super::screen::{self, MenuStatus};
use crate::connection::{ConnectionPhase, ConnectionStatusHandle, ServerTargetHandle};
use crate::discovery::DiscoveryHandle;
use crate::network::VideoHandoff;
use crate::remote_settings::{RemoteSettingsHandle, UpdateRefused};
use crate::settings::{self, AutoConnect, MenuHold, Optics, QuestSettings, WatchSettings};

pub(crate) const PANEL_WIDTH: u32 = 1280;
pub(crate) const PANEL_HEIGHT: u32 = 800;
pub(crate) const RING_SIZE: u32 = 128;
/// Distinct fills of the progress ring (bounds ring repaints per hold).
pub(crate) const RING_STEPS: u16 = 48;
/// Pointer inputs kept while the thread is busy; older ones are merged.
const MAX_QUEUED_POINTER_INPUTS: usize = 64;
/// How often the menu thread re-checks the worker, discovery and the PC's
/// settings (four cheap atomic loads).
const STATUS_POLL: Duration = Duration::from_millis(250);
/// Time between the frames of a flow or a fade in the lens (HUD-9): the
/// headset shows the menu at 72-120 Hz.
const ANIMATION_STEP: Duration = Duration::from_millis(11);
/// How often the stats are sampled: Pulso's numbers and one sample of its
/// latency wave (2 Hz, plan HUD-5). Sampled while the menu is closed too,
/// so the wave is full when Pulso opens; only an open Stats page repaints.
const STATS_INTERVAL: Duration = Duration::from_millis(500);
/// How often the menu logs what its repaints cost, while it repaints.
const PAINT_LOG_INTERVAL: Duration = Duration::from_secs(10);

/// Something the user did in the menu that the XR thread acts on.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum MenuEvent {
    Close,
    HoldChanged(MenuHold),
    /// Switch the headset to this refresh rate.
    RefreshRate(f32),
    /// New desktop screen size or shape (UX-11).
    DesktopLayout(snail_openxr_client::DesktopLayout),
    /// Put the desktop screen in front of the head again.
    DesktopRecenter,
    /// Open or close the in-VR virtual desktop overlay from the menu.
    ToggleVrDesktop,
    /// Show or hide the virtual keyboard anchored below the desktop screen.
    ToggleKeyboard,
    /// Another appearance was picked (BUB-8); the menu's own atlas brings it
    /// to the «Gota» layer, the watch face is repainted with it.
    Appearance(Appearance),
    /// The watch selectors of Settings changed (BUB-8).
    Watch(WatchSettings),
    /// «Reduce motion» of Settings changed (HUD-8).
    ReduceMotion(bool),
    /// The VR brightness slider moved (brightness plan); sent on every step
    /// so the world dims while it is dragged.
    Brightness(crate::settings::Brightness),
}

/// The live state the menu shows and drives. `None` when the network worker
/// could not start.
#[derive(Clone)]
pub(crate) struct MenuLinks {
    pub connection: ConnectionStatusHandle,
    pub remote: RemoteSettingsHandle,
    pub target: ServerTargetHandle,
    pub discovery: Option<DiscoveryHandle>,
    pub video: Option<VideoHandoff>,
    pub desktop: Option<crate::desktop::DesktopHandle>,
}

/// What the renderer needs to know at startup.
pub(crate) struct RendererSetup {
    pub settings: QuestSettings,
    /// Where to save preferences; `None` when the settings file was rejected
    /// (saving would overwrite the user's file with defaults).
    pub settings_dir: Option<PathBuf>,
    pub links: Option<MenuLinks>,
    /// Open the menu on the first focused frame (no PC to connect to yet).
    pub open_at_start: bool,
    /// Headset battery reader for the watch (BUB-7); `None` without
    /// Android. The XR side takes it before this thread starts.
    pub battery: Option<BatterySource>,
}

#[derive(Default)]
struct Inbox {
    pointer: Vec<PointerInput>,
    visible: bool,
    ring_step: Option<u16>,
    keyboard_state: Option<super::keyboard::KeyboardVisualState>,
    keyboard_bubble_state: Option<super::keyboard::KeyboardBubbleVisualState>,
    display_refresh: Option<DisplayRefresh>,
    /// «Rocío» layout on or off (plan B), from the XR thread.
    rocio: Option<bool>,
    /// The active drop whose screen the lens shows.
    bubble: Option<Bubble>,
    /// The «Space drag» switch of the Streamers bubble (MB-2), to persist.
    space_drag: Option<bool>,
    dirty: bool,
    shutdown: bool,
}

#[derive(Default)]
struct Outbox {
    panel: Option<Arc<OverlayImage>>,
    ring: Option<(u16, Arc<OverlayImage>)>,
    keyboard: Option<Arc<OverlayImage>>,
    keyboard_bubble: Option<Arc<OverlayImage>>,
    atlas: Option<RocioAtlas>,
}

/// Atlas of the «Gota» layer (drop icons and hover labels) and where each
/// picture is in it.
#[derive(Clone)]
pub(crate) struct RocioAtlas {
    pub image: Arc<OverlayImage>,
    pub layout: AtlasLayout,
    /// Appearance the atlas was painted in: the «Gota» layer switches to it
    /// (with the wave) when this atlas arrives, so drops and icons agree.
    pub appearance: Appearance,
    /// Language of the labels; the «Streamers» bubble follows it.
    pub language: snail_ui::Language,
}

struct Shared {
    inbox: Mutex<Inbox>,
    wake: Condvar,
    outbox: Mutex<Outbox>,
    atlas_revision: AtomicU64,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// XR-thread handle of the rendering thread.
pub(crate) struct MenuRenderer {
    shared: Arc<Shared>,
    events: Receiver<MenuEvent>,
    thread: Option<JoinHandle<()>>,
}

impl MenuRenderer {
    pub(crate) fn spawn(setup: RendererSetup) -> std::io::Result<Self> {
        let shared = Arc::new(Shared {
            inbox: Mutex::new(Inbox {
                dirty: true,
                ..Inbox::default()
            }),
            wake: Condvar::new(),
            outbox: Mutex::new(Outbox::default()),
            atlas_revision: AtomicU64::new(0),
        });
        let (sender, events) = mpsc::channel();
        let thread_shared = shared.clone();
        let thread = std::thread::Builder::new()
            .name("snailxr-menu".to_owned())
            .spawn(move || run(&thread_shared, &sender, setup))?;
        Ok(Self {
            shared,
            events,
            thread: Some(thread),
        })
    }

    fn send(&self, update: impl FnOnce(&mut Inbox)) {
        let mut inbox = lock(&self.shared.inbox);
        update(&mut inbox);
        inbox.dirty = true;
        drop(inbox);
        self.shared.wake.notify_one();
    }

    pub(crate) fn set_visible(&self, visible: bool) {
        self.send(|inbox| inbox.visible = visible);
    }

    pub(crate) fn send_pointer(&self, input: PointerInput) {
        self.send(|inbox| {
            inbox.pointer.push(input);
            if inbox.pointer.len() > MAX_QUEUED_POINTER_INPUTS {
                inbox.pointer = coalesce(&inbox.pointer);
                if inbox.pointer.len() > MAX_QUEUED_POINTER_INPUTS {
                    // Pathological press/release spam: keep the newest.
                    let excess = inbox.pointer.len() - MAX_QUEUED_POINTER_INPUTS;
                    inbox.pointer.drain(..excess);
                }
            }
        });
    }

    /// Headset refresh rates as the XR loop sees them.
    pub(crate) fn set_display_refresh(&self, refresh: DisplayRefresh) {
        self.send(|inbox| inbox.display_refresh = Some(refresh));
    }

    /// Lays the menu out as the «Rocío» lens, or as the UX-9 panel (plan B).
    pub(crate) fn set_rocio(&self, rocio: bool) {
        self.send(|inbox| inbox.rocio = Some(rocio));
    }

    /// Persists the «Space drag» switch (`space_drag=` in the settings file).
    pub(crate) fn set_space_drag(&self, on: bool) {
        self.send(|inbox| inbox.space_drag = Some(on));
    }

    /// Shows the screen of `bubble` in the lens.
    pub(crate) fn select_bubble(&self, bubble: Bubble) {
        self.send(|inbox| inbox.bubble = Some(bubble));
    }

    /// Latest atlas of the «Gota» layer only if its revision is greater than
    /// `seen` (lock-free fast path on idle XR frames).
    pub(crate) fn atlas_since(&self, seen: u64) -> Option<RocioAtlas> {
        if self.shared.atlas_revision.load(Ordering::Acquire) <= seen {
            return None;
        }
        self.shared.outbox.try_lock().ok()?.atlas.clone()
    }

    pub(crate) fn request_ring(&self, step: Option<u16>) {
        self.send(|inbox| inbox.ring_step = step);
    }

    pub(crate) fn request_keyboard(&self, state: super::keyboard::KeyboardVisualState) {
        self.send(|inbox| inbox.keyboard_state = Some(state));
    }

    pub(crate) fn request_keyboard_bubble(
        &self,
        state: super::keyboard::KeyboardBubbleVisualState,
    ) {
        self.send(|inbox| inbox.keyboard_bubble_state = Some(state));
    }

    pub(crate) fn try_event(&self) -> Option<MenuEvent> {
        self.events.try_recv().ok()
    }

    /// Latest panel image; `None` when the thread is publishing right now.
    pub(crate) fn panel_image(&self) -> Option<Arc<OverlayImage>> {
        self.shared.outbox.try_lock().ok()?.panel.clone()
    }

    pub(crate) fn ring_image(&self) -> Option<(u16, Arc<OverlayImage>)> {
        self.shared.outbox.try_lock().ok()?.ring.clone()
    }

    pub(crate) fn keyboard_image(&self) -> Option<Arc<OverlayImage>> {
        self.shared.outbox.try_lock().ok()?.keyboard.clone()
    }

    pub(crate) fn keyboard_bubble_image(&self) -> Option<Arc<OverlayImage>> {
        self.shared.outbox.try_lock().ok()?.keyboard_bubble.clone()
    }
}

impl Drop for MenuRenderer {
    fn drop(&mut self) {
        self.send(|inbox| inbox.shutdown = true);
        if let Some(thread) = self.thread.take() {
            if thread.join().is_err() {
                log::error!("SnailXR menu thread panicked");
            }
        }
    }
}

/// Shrinks a backlog of inputs without losing what widgets react to: each run
/// with the same trigger state keeps its first input (where a press or
/// release happened) and its last one (where the pointer is now), with the
/// scroll of the run added up.
pub(crate) fn coalesce(inputs: &[PointerInput]) -> Vec<PointerInput> {
    let mut merged: Vec<PointerInput> = Vec::with_capacity(inputs.len().min(8));
    let mut run_start = 0;
    for input in inputs {
        let same_run = merged
            .last()
            .is_some_and(|last| last.primary == input.primary);
        if !same_run {
            run_start = merged.len();
            merged.push(*input);
        } else if merged.len() - 1 == run_start {
            merged.push(*input);
        } else {
            let last = merged.last_mut().expect("run has two entries");
            last.position = input.position;
            last.scroll += input.scroll;
        }
    }
    merged
}

fn to_ui_language(language: settings::Language) -> usize {
    match language {
        settings::Language::English => 0,
        settings::Language::Spanish => 1,
    }
}

fn to_settings_language(index: usize) -> settings::Language {
    match LANGUAGES.get(index) {
        Some(snail_ui::Language::Spanish) => settings::Language::Spanish,
        _ => settings::Language::English,
    }
}

/// Publishes `pixels` as the next image in `slot`, reusing the previous
/// buffer when the XR thread no longer holds it.
fn next_image(previous: Option<Arc<OverlayImage>>, canvas: &Canvas, revision: u64) -> OverlayImage {
    let mut rgba = previous
        .and_then(|image| Arc::try_unwrap(image).ok())
        .map(|image| image.rgba)
        .unwrap_or_default();
    rgba.clear();
    rgba.extend_from_slice(canvas.as_bytes());
    let bounds = canvas.bounds();
    OverlayImage {
        width: bounds.w as u32,
        height: bounds.h as u32,
        revision,
        rgba,
    }
}

/// Paints the hold-B ring: a dark disc, a track, the fill and a "B".
pub(crate) struct RingPainter {
    canvas: Canvas,
    fonts: Fonts,
    theme: Theme,
}

impl RingPainter {
    pub(crate) fn new() -> Result<Self, snail_ui::FontError> {
        Ok(Self {
            canvas: Canvas::new(RING_SIZE, RING_SIZE),
            fonts: Fonts::embedded()?,
            theme: Theme::default(),
        })
    }

    /// The ring in the colors of `appearance` (its digits stay in Noto).
    pub(crate) fn set_appearance(&mut self, appearance: Appearance) {
        self.theme = appearance.theme();
    }

    pub(crate) fn paint(&mut self, step: u16) -> &Canvas {
        let size = RING_SIZE as f32;
        let center = Point::new(size * 0.5, size * 0.5);
        let fill = f32::from(step.min(RING_STEPS)) / f32::from(RING_STEPS);
        self.canvas.clear(Color::TRANSPARENT);
        self.canvas
            .fill_circle(center, size * 0.47, self.theme.background);
        self.canvas.stroke_arc(
            center,
            size * 0.36,
            size * 0.09,
            0.0,
            1.0,
            self.theme.border,
        );
        self.canvas.stroke_arc(
            center,
            size * 0.36,
            size * 0.09,
            0.0,
            fill,
            self.theme.accent,
        );
        self.fonts.draw_in(
            &mut self.canvas,
            TextStyle::new(size * 0.32, Weight::Bold, self.theme.text),
            Rect::new(0.0, 0.0, size, size),
            Align::Center,
            "B",
        );
        &self.canvas
    }
}

/// The menu thread's view of the live handles.
struct Live {
    links: MenuLinks,
    connection_revision: Option<u64>,
    remote_revision: Option<u64>,
    discovery_revision: Option<u64>,
    desktop_revision: Option<u64>,
    started: Instant,
    previous_sample: Option<StatsSample>,
    next_stats: Instant,
}

impl Live {
    fn new(links: MenuLinks) -> Self {
        let now = Instant::now();
        Self {
            links,
            connection_revision: None,
            remote_revision: None,
            discovery_revision: None,
            desktop_revision: None,
            started: now,
            previous_sample: None,
            next_stats: now,
        }
    }

    /// True when any handle moved since the last [`Self::refresh`].
    fn moved(&self) -> bool {
        Some(self.links.connection.revision()) != self.connection_revision
            || Some(self.links.remote.revision()) != self.remote_revision
            || self
                .links
                .discovery
                .as_ref()
                .is_some_and(|discovery| Some(discovery.revision()) != self.discovery_revision)
            || self
                .links
                .desktop
                .as_ref()
                .is_some_and(|desktop| Some(desktop.view().revision) != self.desktop_revision)
    }

    /// Copies what changed into `model`. Returns whether anything did.
    fn refresh(&mut self, model: &mut MenuModel) -> bool {
        let mut changed = false;
        let revision = self.links.connection.revision();
        if Some(revision) != self.connection_revision {
            self.connection_revision = Some(revision);
            model.status = MenuStatus::Connection(self.links.connection.snapshot());
            changed = true;
        }
        let revision = self.links.remote.revision();
        if Some(revision) != self.remote_revision {
            self.remote_revision = Some(revision);
            model.remote.settings = self.links.remote.snapshot();
            if !model.remote.settings.available {
                model.remote.discard_edits();
            }
            changed = true;
        }
        if let Some(discovery) = &self.links.discovery {
            let revision = discovery.revision();
            if Some(revision) != self.discovery_revision {
                self.discovery_revision = Some(revision);
                model.connect.servers = discovery.servers();
                changed = true;
            }
        }
        if let Some(desktop) = &self.links.desktop {
            let view = desktop.view();
            if Some(view.revision) != self.desktop_revision {
                self.desktop_revision = Some(view.revision);
                model.desktop.view = view;
                changed = true;
            }
        }
        changed
    }

    /// True when the stats are due for a sample.
    fn stats_due(&self, now: Instant) -> bool {
        self.links.video.is_some() && now >= self.next_stats
    }

    /// Samples the video counters, once per interval unless `force`d (a
    /// page just opened). Scheduled samples also feed the latency history.
    /// Returns the previous numbers when it sampled.
    fn sample_stats(&mut self, model: &mut MenuModel, force: bool) -> Option<StatsView> {
        let now = Instant::now();
        if !force && now < self.next_stats {
            return None;
        }
        let at_seconds = now.duration_since(self.started).as_secs_f64();
        if force
            && self
                .previous_sample
                .is_some_and(|previous| at_seconds - previous.at_seconds < 0.2)
        {
            return None;
        }
        self.next_stats = now + STATS_INTERVAL;
        let video = self.links.video.as_ref()?;
        let report = video.report();
        let sample = StatsSample {
            at_seconds,
            presented: report.presentation_selected,
            late_drops: report.presentation_late_drops,
        };
        let (frames_per_second, late_frames) = self
            .previous_sample
            .map_or((None, 0), |previous| rates(previous, sample));
        self.previous_sample = Some(sample);
        let resolution = video.negotiated_geometry();
        let milliseconds = |nanoseconds: i64| nanoseconds as f32 / 1e6;
        let stats = StatsView {
            resolution,
            codec: resolution.map(|_| match video.negotiated_codec() {
                snail_codec::VideoCodec::Avc => "H.264",
                snail_codec::VideoCodec::Hevc => "HEVC",
            }),
            frames_per_second: frames_per_second.filter(|_| resolution.is_some()),
            latency_ms: report
                .e2e_latency
                .pose_age_at_present
                .map(|summary| (milliseconds(summary.p50_ns), milliseconds(summary.p95_ns))),
            late_frames,
            round_trip_ms: report.e2e_latency.rtt_ns.map(|ns| ns as f32 / 1e6),
        };
        if !force {
            let p50 = stats.latency_ms.map(|(p50, _)| p50);
            model
                .latency_history
                .push(p50.filter(|_| stats.resolution.is_some()));
        }
        Some(std::mem::replace(&mut model.stats, stats))
    }
}

/// What the menu's repaints cost, logged every [`PAINT_LOG_INTERVAL`]
/// while it repaints: the number to check on the headset (HUD-5).
#[derive(Default)]
struct PaintClock {
    full: (u32, Duration),
    region: (u32, Duration),
    since: Option<Instant>,
}

impl PaintClock {
    fn record(&mut self, outcome: FrameOutcome, elapsed: Duration) {
        if !outcome.repainted {
            return;
        }
        let slot = if outcome.partial {
            &mut self.region
        } else {
            &mut self.full
        };
        slot.0 += 1;
        slot.1 += elapsed;
        let since = *self.since.get_or_insert_with(Instant::now);
        if since.elapsed() >= PAINT_LOG_INTERVAL {
            let mean = |(count, total): (u32, Duration)| {
                total.as_secs_f64() * 1e3 / f64::from(count.max(1))
            };
            log::info!(
                "SnailXR menu paint: {} full ({:.2} ms), {} by region ({:.2} ms)",
                self.full.0,
                mean(self.full),
                self.region.0,
                mean(self.region)
            );
            *self = Self::default();
        }
    }
}

fn optics_index(optics: Optics) -> usize {
    match optics {
        Optics::Nominal => 0,
        Optics::Headset => 1,
    }
}

fn initial_model(setup: &RendererSetup) -> MenuModel {
    let settings = &setup.settings;
    let mut model = MenuModel {
        status: if setup.settings_dir.is_none() {
            MenuStatus::SettingsRejected
        } else {
            MenuStatus::NotConfigured
        },
        language: to_ui_language(settings.language),
        hold_seconds: settings.menu_hold.seconds(),
        optics: optics_index(settings.optics),
        startup_optics: optics_index(settings.optics),
        ..MenuModel::default()
    };
    model.connect.autoconnect = settings.autoconnect == AutoConnect::On;
    model.connect.remembered = settings.server;
    model.connect.remembered_id = settings.server_id;
    model.connect.target = setup.links.as_ref().and_then(|links| links.target.get().1);
    model.desktop.layout = settings.desktop.layout();
    model.set_appearance(settings.appearance);
    model.reduce_motion = settings.reduce_motion;
    model.brightness = settings.brightness.percent();
    model.with_watch(settings.watch)
}

/// Everything the render thread does about one interact pass's actions
/// besides repainting.
struct Effects<'a> {
    events: &'a Sender<MenuEvent>,
    links: Option<&'a MenuLinks>,
    settings: &'a mut QuestSettings,
    settings_dir: Option<&'a std::path::Path>,
}

impl Effects<'_> {
    fn connect(&mut self, model: &mut MenuModel, request: ConnectRequest) {
        let Some(links) = self.links else {
            return;
        };
        links.target.set(Some(request.endpoints));
        let same_pc = model.connect.remembered == Some(request.endpoints);
        let server_id = request
            .server_id
            .or(model.connect.remembered_id.filter(|_| same_pc));
        model.connect.target = Some(request.endpoints);
        model.connect.remembered = Some(request.endpoints);
        model.connect.remembered_id = server_id;
        self.settings.server = Some(request.endpoints);
        self.settings.server_id = server_id;
        log::info!("SnailXR menu: connecting to {}", request.endpoints.control);
        self.save();
    }

    /// The remembered PC answered from a new address: follow it, unless a
    /// session with the old address is up.
    fn follow_moved_server(&mut self, model: &mut MenuModel) {
        let Some(moved) = model.connect.moved_remembered_server().cloned() else {
            return;
        };
        let established = matches!(
            &model.status,
            MenuStatus::Connection(status) if matches!(
                status.phase,
                ConnectionPhase::SyncingClock
                    | ConnectionPhase::WaitingForStream
                    | ConnectionPhase::Streaming
            )
        );
        let aimed_at_old =
            model.connect.target.is_some() && model.connect.target == model.connect.remembered;
        if established || !aimed_at_old {
            return;
        }
        log::info!(
            "SnailXR menu: \"{}\" moved to {}; following it",
            moved.name,
            moved.endpoints.control
        );
        self.connect(
            model,
            ConnectRequest {
                endpoints: moved.endpoints,
                server_id: Some(moved.server_id),
            },
        );
    }

    fn apply(&mut self, model: &mut MenuModel, actions: ScreenActions) -> bool {
        let mut save = false;
        if actions.close {
            let _ = self.events.send(MenuEvent::Close);
        }
        if let Some(request) = actions.connect {
            self.connect(model, request);
        }
        if actions.tab_changed && model.current_tab() == Tab::Stream {
            // Fresh values (and ranges) whenever the page is opened.
            if let Some(links) = self.links {
                links.remote.request_refresh();
            }
        }
        if actions.disconnect {
            if let Some(links) = self.links {
                links.target.set(None);
                log::info!("SnailXR menu: disconnected");
            }
            model.connect.target = None;
        }
        if actions.autoconnect_changed {
            self.settings.autoconnect = if model.connect.autoconnect {
                AutoConnect::On
            } else {
                AutoConnect::Off
            };
            save = true;
        }
        if let Some(hz) = actions.refresh_hz {
            let _ = self.events.send(MenuEvent::RefreshRate(hz));
            let rounded = hz.round() as u16;
            self.settings.refresh_hz = Some(rounded);
            // The PC encodes at the headset's rate when it can.
            model
                .remote
                .edit(SettingId::REFRESH_HZ, SettingValue::U32(u32::from(rounded)));
            save = true;
        }
        if actions.optics_changed {
            self.settings.optics = if model.optics == 0 {
                Optics::Nominal
            } else {
                Optics::Headset
            };
            save = true;
        }
        if actions.language_changed {
            self.settings.language = to_settings_language(model.language);
            save = true;
        }
        if let Some(source_id) = actions.desktop_source {
            if let Some(desktop) = self.links.and_then(|links| links.desktop.as_ref()) {
                if desktop.select(source_id) {
                    log::info!("SnailXR menu: show monitor {source_id}");
                }
            }
        }
        if actions.desktop_layout_changed {
            let layout = model.desktop.layout.clamped();
            model.desktop.layout = layout;
            let _ = self.events.send(MenuEvent::DesktopLayout(layout));
            self.settings.desktop = crate::settings::DesktopScreen::from_layout(layout);
            save = true;
        }
        if actions.desktop_recenter {
            let _ = self.events.send(MenuEvent::DesktopRecenter);
        }
        if actions.toggle_vr_desktop {
            let _ = self.events.send(MenuEvent::ToggleVrDesktop);
        }
        if actions.toggle_keyboard {
            let _ = self.events.send(MenuEvent::ToggleKeyboard);
        }
        if actions.appearance_changed {
            let appearance = model.appearance();
            log::info!("SnailXR menu: appearance {}", appearance.key());
            self.settings.appearance = appearance;
            let _ = self.events.send(MenuEvent::Appearance(appearance));
            save = true;
        }
        if actions.watch_changed {
            self.settings.watch = model.watch();
            let _ = self.events.send(MenuEvent::Watch(self.settings.watch));
            save = true;
        }
        if actions.motion_changed {
            self.settings.reduce_motion = model.reduce_motion;
            let _ = self
                .events
                .send(MenuEvent::ReduceMotion(model.reduce_motion));
            save = true;
        }
        if actions.brightness_changed {
            self.settings.brightness = model.brightness();
            let _ = self
                .events
                .send(MenuEvent::Brightness(self.settings.brightness));
            // Saved once the trigger dragging the slider is released.
            model.brightness_unsaved = true;
        }
        if actions.hold_changed {
            self.settings.menu_hold = model.menu_hold();
            let _ = self
                .events
                .send(MenuEvent::HoldChanged(self.settings.menu_hold));
            save = true;
        }
        if save {
            if model.brightness_unsaved {
                model.brightness_unsaved = false;
                log::info!(
                    "SnailXR menu: brightness {} %",
                    self.settings.brightness.percent()
                );
            }
            self.save();
        }
        actions.language_changed
    }

    /// Saves the brightness once the trigger dragging its slider is
    /// released, instead of writing the file on every step.
    fn save_brightness(&mut self, model: &mut MenuModel, trigger_held: bool) {
        if model.brightness_unsaved && !trigger_held {
            model.brightness_unsaved = false;
            log::info!(
                "SnailXR menu: brightness {} %",
                self.settings.brightness.percent()
            );
            self.save();
        }
    }

    /// Sends the edits made so far, unless the trigger is still held (a
    /// slider being dragged) or the previous update is unanswered.
    fn flush_edits(&mut self, model: &mut MenuModel, trigger_held: bool) -> bool {
        let Some(links) = self.links else {
            model.remote.discard_edits();
            return false;
        };
        if trigger_held || !model.remote.has_edits() || model.remote.settings.pending.is_some() {
            return false;
        }
        let edits = model.remote.take_edits();
        if edits.is_empty() {
            return true;
        }
        match links.remote.request_update(&edits) {
            Ok(request) => log::info!("SnailXR menu: settings update #{request}: {edits:?}"),
            Err(UpdateRefused::Busy) => model.remote.restore_edits(edits),
            Err(refused) => log::warn!("SnailXR menu: settings update not sent: {refused:?}"),
        }
        // Show the update as in flight right away (no flicker back).
        model.remote.settings = links.remote.snapshot();
        true
    }

    fn save(&self) {
        save(self.settings_dir, self.settings);
    }
}

fn run(shared: &Shared, events: &Sender<MenuEvent>, setup: RendererSetup) {
    let mut appearance = setup.settings.appearance;
    let (mut panel, mut ring, mut atlas_fonts, mut keyboard) = match (
        Panel::with_appearance(PANEL_WIDTH, PANEL_HEIGHT, appearance),
        RingPainter::new(),
        Fonts::with_set(appearance.font_category().set()),
        super::keyboard::KeyboardPainter::new(appearance),
    ) {
        (Ok(panel), Ok(ring), Ok(fonts), Ok(keyboard)) => (panel, ring, fonts, keyboard),
        (Err(error), _, _, _)
        | (_, Err(error), _, _)
        | (_, _, Err(error), _)
        | (_, _, _, Err(error)) => {
            log::error!("SnailXR menu disabled: embedded fonts failed to load: {error}");
            return;
        }
    };
    let mut model = initial_model(&setup);
    let mut settings = setup.settings;
    let mut live = setup.links.clone().map(Live::new);
    panel.set_language(model.ui_language());
    let mut atlas_revision = 0_u64;
    ring.set_appearance(appearance);
    let mut publish_atlas = |fonts: &mut Fonts, appearance, language| {
        let (canvas, layout) = rocio::paint_atlas(fonts, appearance, language);
        let previous = lock(&shared.outbox).atlas.take().map(|atlas| atlas.image);
        atlas_revision += 1;
        let image = Arc::new(next_image(previous, &canvas, atlas_revision));
        lock(&shared.outbox).atlas = Some(RocioAtlas {
            image,
            layout,
            appearance,
            language,
        });
        shared.atlas_revision.store(atlas_revision, Ordering::Release);
    };
    let mut atlas_needed = false;
    // Tab last shown by each drop, so a drop reopens where it was left.
    let mut drop_tabs = Bubble::ALL.map(|bubble| screen::tab_index(bubble.tabs()[0]));
    let mut last_pointer = PointerInput::default();
    let mut keyboard_bubble = super::keyboard::KeyboardBubblePainter::new(appearance);
    let mut paint_clock = PaintClock::default();
    let mut panel_revision = 0_u64;
    let mut ring_revision = 0_u64;
    let mut keyboard_revision = 1_u64;
    let mut keyboard_bubble_revision = 1_u64;
    let mut painted_ring = None;
    let mut painted_keyboard = super::keyboard::KeyboardVisualState::default();
    let mut painted_keyboard_bubble = super::keyboard::KeyboardBubbleVisualState::default();
    // Paint the initial keyboard and bubble images right away so they show without flicker.
    {
        let image = next_image(None, keyboard.paint(painted_keyboard), keyboard_revision);
        let bubble_image = next_image(
            None,
            keyboard_bubble.paint(painted_keyboard_bubble),
            keyboard_bubble_revision,
        );
        let mut outbox = lock(&shared.outbox);
        outbox.keyboard = Some(Arc::new(image));
        outbox.keyboard_bubble = Some(Arc::new(bubble_image));
    }
    // The first image is painted right away so the menu opens instantly.
    let mut paint_hidden = true;
    let mut was_visible = false;
    // Flows and fades of the lens run on this clock (HUD-9).
    let clock = Instant::now();
    loop {
        let (
            batch,
            visible,
            ring_step,
            keyboard_state,
            keyboard_bubble_state,
            display_refresh,
            layout_rocio,
            bubble,
            space_drag,
        ) = {
            let mut inbox = lock(&shared.inbox);
            loop {
                if inbox.shutdown {
                    drop(inbox);
                    let mut effects = Effects {
                        events,
                        links: setup.links.as_ref(),
                        settings: &mut settings,
                        settings_dir: setup.settings_dir.as_deref(),
                    };
                    effects.save_brightness(&mut model, false);
                    return;
                }
                let stats_due = live
                    .as_ref()
                    .is_some_and(|live| live.stats_due(Instant::now()));
                if inbox.dirty || stats_due || live.as_ref().is_some_and(Live::moved) {
                    break;
                }
                if panel.animating() && inbox.visible {
                    // A flow or a fade is under way: next step at the
                    // display's pace, input or not.
                    inbox = shared
                        .wake
                        .wait_timeout(inbox, ANIMATION_STEP)
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .0;
                    break;
                }
                inbox = if live.is_some() {
                    shared
                        .wake
                        .wait_timeout(inbox, STATUS_POLL)
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .0
                } else {
                    shared
                        .wake
                        .wait(inbox)
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                };
                if model.remote.has_edits() && !inbox.dirty {
                    // Edits wait for the previous update: poll, do not spin.
                    break;
                }
            }
            inbox.dirty = false;
            (
                std::mem::take(&mut inbox.pointer),
                inbox.visible,
                inbox.ring_step,
                inbox.keyboard_state.take(),
                inbox.keyboard_bubble_state.take(),
                inbox.display_refresh.take(),
                inbox.rocio.take(),
                inbox.bubble.take(),
                inbox.space_drag.take(),
            )
        };

        if let Some(step) = ring_step.filter(|step| painted_ring != Some(*step)) {
            let previous = lock(&shared.outbox).ring.take().map(|(_, image)| image);
            ring_revision += 1;
            let image = next_image(previous, ring.paint(step), ring_revision);
            lock(&shared.outbox).ring = Some((step, Arc::new(image)));
            painted_ring = Some(step);
        }

        if let Some(state) = keyboard_state.filter(|state| *state != painted_keyboard) {
            let previous = lock(&shared.outbox).keyboard.take();
            keyboard_revision += 1;
            let image = next_image(previous, keyboard.paint(state), keyboard_revision);
            lock(&shared.outbox).keyboard = Some(Arc::new(image));
            painted_keyboard = state;
        }

        if let Some(state) =
            keyboard_bubble_state.filter(|state| *state != painted_keyboard_bubble)
        {
            let previous = lock(&shared.outbox).keyboard_bubble.take();
            keyboard_bubble_revision += 1;
            let image = next_image(
                previous,
                keyboard_bubble.paint(state),
                keyboard_bubble_revision,
            );
            lock(&shared.outbox).keyboard_bubble = Some(Arc::new(image));
            painted_keyboard_bubble = state;
        }

        let mut effects = Effects {
            events,
            links: setup.links.as_ref(),
            settings: &mut settings,
            settings_dir: setup.settings_dir.as_deref(),
        };
        let mut model_changed = false;
        if let Some(on) = space_drag.filter(|on| *on != effects.settings.space_drag) {
            effects.settings.space_drag = on;
            log::info!("SnailXR menu: space drag {}", if on { "on" } else { "off" });
            effects.save();
        }
        if let Some(refresh) = display_refresh.filter(|refresh| *refresh != model.display_refresh) {
            model.display_refresh = refresh;
            model_changed = true;
        }
        if let Some(live) = live.as_mut() {
            if live.refresh(&mut model) {
                effects.follow_moved_server(&mut model);
                model_changed = true;
            }
            if let Some(before) = live.sample_stats(&mut model, false) {
                // Only the open Stats page shows these; when it is in
                // view, repaint just what changed (Pulso's wave moves on
                // every sample).
                let regions = (visible && !model_changed)
                    .then(|| {
                        let bounds = panel.canvas().bounds();
                        screen::stats_live_regions(panel.theme(), bounds, &model, &before)
                    })
                    .flatten();
                match regions {
                    Some(regions) => {
                        for region in regions {
                            panel.invalidate_region(region);
                        }
                    }
                    None => {
                        let pc_rtt_changed = model.rocio
                            && matches!(model.current_tab(), Tab::Connect | Tab::Connection)
                            && model.stats.round_trip_ms.map(|ms| format!("{ms:.1}"))
                                != before.round_trip_ms.map(|ms| format!("{ms:.1}"));
                        model_changed |= model.current_tab() == Tab::Stats || pc_rtt_changed;
                    }
                }
            }
        }
        model_changed |= effects.flush_edits(&mut model, last_pointer.primary);
        effects.save_brightness(&mut model, last_pointer.primary);
        if let Some(rocio) = layout_rocio.filter(|rocio| *rocio != model.rocio) {
            model.rocio = rocio;
            model_changed = true;
            paint_hidden = true;
            if rocio && shared.atlas_revision.load(Ordering::Relaxed) == 0 {
                atlas_needed = true;
            }
        }
        if was_visible && !visible {
            panel.cancel_fade();
        }
        was_visible = visible;
        if let Some(bubble) = bubble {
            let shown = Bubble::of_tab(model.current_tab());
            if shown != bubble {
                panel.cancel_fade();
                drop_tabs[shown.index()] = model.tab;
                model.tab = drop_tabs[bubble.index()];
                model.connect.manual = None;
                model_changed = true;
                // Painted while the lens hides it, ready when it comes back.
                paint_hidden = true;
                match model.current_tab() {
                    Tab::Stats => {
                        if let Some(live) = live.as_mut() {
                            live.sample_stats(&mut model, true);
                        }
                    }
                    Tab::Stream => {
                        if let Some(links) = effects.links {
                            links.remote.request_refresh();
                        }
                    }
                    _ => {}
                }
            }
        }
        if model_changed {
            panel.invalidate();
        }

        // Hidden menus still apply queued pointer input: the reset sent on
        // close must clear hover/press before the next opening shows it.
        if !(visible || paint_hidden || !batch.is_empty()) {
            continue;
        }
        paint_hidden = false;
        let mut inputs = coalesce(&batch);
        if inputs.is_empty() {
            inputs.push(PointerInput {
                scroll: 0.0,
                ..last_pointer
            });
        }
        let mut repainted = false;
        panel.set_reduce_motion(model.reduce_motion);
        for input in inputs {
            let mut actions = ScreenActions::default();
            let started = Instant::now();
            panel.set_time(clock.elapsed().as_secs_f64());
            let outcome = panel.frame(input, |ui| screen::build(ui, &mut model, &mut actions));
            paint_clock.record(outcome, started.elapsed());
            repainted |= outcome.repainted;
            last_pointer = input;
            if actions.tab_changed && model.current_tab() == Tab::Stats {
                if let Some(live) = live.as_mut() {
                    live.sample_stats(&mut model, true);
                }
            }
            if actions.appearance_changed && model.appearance() != appearance {
                let next = model.appearance();
                match (
                    panel.set_appearance(next),
                    Fonts::with_set(next.font_category().set()),
                    super::keyboard::KeyboardPainter::new(next),
                ) {
                    (Ok(()), Ok(fonts), Ok(painter)) => {
                        appearance = next;
                        atlas_fonts = fonts;
                        keyboard = painter;
                        keyboard_bubble.set_appearance(next);
                        ring.set_appearance(next);
                        painted_ring = None;
                        let mut outbox = lock(&shared.outbox);
                        outbox.ring = None;
                        let previous = outbox.keyboard.take();
                        let previous_bubble = outbox.keyboard_bubble.take();
                        drop(outbox);
                        keyboard_revision += 1;
                        let image = next_image(
                            previous,
                            keyboard.paint(painted_keyboard),
                            keyboard_revision,
                        );
                        keyboard_bubble_revision += 1;
                        let bubble_image = next_image(
                            previous_bubble,
                            keyboard_bubble.paint(painted_keyboard_bubble),
                            keyboard_bubble_revision,
                        );
                        let mut outbox = lock(&shared.outbox);
                        outbox.keyboard = Some(Arc::new(image));
                        outbox.keyboard_bubble = Some(Arc::new(bubble_image));
                        atlas_needed = true;
                    }
                    (Err(error), _, _) | (_, Err(error), _) | (_, _, Err(error)) => {
                        log::error!("SnailXR menu: appearance {} failed: {error}", next.key());
                        let _ = panel.set_appearance(appearance);
                        model.set_appearance(appearance);
                        actions.appearance_changed = false;
                    }
                }
            }
            let relabel = effects.apply(&mut model, actions);
            let external_change = actions.connect.is_some()
                || actions.disconnect
                || actions.refresh_hz.is_some()
                || (actions.tab_changed && model.current_tab() == Tab::Stats);
            let follow_up =
                relabel || actions.appearance_changed || external_change || actions.tab_changed;
            if relabel {
                panel.set_language(model.ui_language());
                if model.rocio {
                    atlas_needed = true;
                }
            }
            if follow_up {
                if external_change {
                    panel.invalidate();
                }
                // Show the effect of the action (new language, new target…).
                let started = Instant::now();
                panel.set_time(clock.elapsed().as_secs_f64());
                let outcome = panel.frame(input, |ui| {
                    screen::build(ui, &mut model, &mut ScreenActions::default())
                });
                paint_clock.record(outcome, started.elapsed());
                repainted |= outcome.repainted;
            }
        }
        if effects.flush_edits(&mut model, last_pointer.primary) {
            panel.invalidate();
            let started = Instant::now();
            panel.set_time(clock.elapsed().as_secs_f64());
            let outcome = panel.frame(last_pointer, |ui| {
                screen::build(ui, &mut model, &mut ScreenActions::default())
            });
            paint_clock.record(outcome, started.elapsed());
            repainted |= outcome.repainted;
        }
        effects.save_brightness(&mut model, last_pointer.primary);
        if repainted {
            let previous = lock(&shared.outbox).panel.take();
            panel_revision += 1;
            let image = next_image(previous, panel.canvas(), panel_revision);
            lock(&shared.outbox).panel = Some(Arc::new(image));
        }
        if atlas_needed && model.rocio {
            atlas_needed = false;
            publish_atlas(&mut atlas_fonts, appearance, model.ui_language());
        }
    }
}

fn save(directory: Option<&std::path::Path>, settings: &QuestSettings) {
    let Some(directory) = directory else {
        return;
    };
    match settings::save_settings(directory, settings) {
        Ok(path) => log::info!(
            "SnailXR menu saved preferences to {}: server={:?} autoconnect={:?} language={:?} menu_hold={}s refresh={:?} optics={:?} appearance={} watch={:?} reduce_motion={}",
            path.display(),
            settings.server.map(|server| server.control),
            settings.autoconnect,
            settings.language,
            settings.menu_hold.seconds(),
            settings.refresh_hz,
            settings.optics,
            settings.appearance.key(),
            settings.watch,
            settings.reduce_motion
        ),
        Err(error) => log::error!("SnailXR menu could not save preferences: {error}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(x: f32, primary: bool, scroll: f32) -> PointerInput {
        PointerInput {
            position: Some(Point::new(x, 10.0)),
            primary,
            scroll,
        }
    }

    #[test]
    fn coalescing_keeps_every_press_and_release() {
        let inputs = [
            at(1.0, false, 0.5),
            at(2.0, false, 0.25),
            at(3.0, false, 0.25),
            at(4.0, true, 0.0),
            at(5.0, true, 0.0),
            at(6.0, true, 0.0),
            at(7.0, false, 0.0),
        ];
        let merged = coalesce(&inputs);
        assert_eq!(
            merged,
            [
                at(1.0, false, 0.5),
                at(3.0, false, 0.5),
                at(4.0, true, 0.0),
                at(6.0, true, 0.0),
                at(7.0, false, 0.0),
            ]
        );
        assert!(coalesce(&[]).is_empty());
        let single = [at(1.0, true, 0.0)];
        assert_eq!(coalesce(&single), single);
    }

    #[test]
    fn ring_fill_grows_with_the_step() {
        let mut painter = RingPainter::new().unwrap();
        let accent = Theme::default().accent;
        let accent_pixels = |painter: &mut RingPainter, step| {
            let premultiplied = accent.premultiplied();
            painter
                .paint(step)
                .pixels()
                .iter()
                .filter(|pixel| **pixel == premultiplied)
                .count()
        };
        let empty = accent_pixels(&mut painter, 0);
        let half = accent_pixels(&mut painter, RING_STEPS / 2);
        let full = accent_pixels(&mut painter, RING_STEPS);
        assert_eq!(empty, 0);
        assert!(half > 100 && full > half + half / 2, "{half} {full}");
        // Corners stay transparent so the ring floats over the scene.
        assert_eq!(painter.paint(RING_STEPS).pixel(0, 0), [0, 0, 0, 0]);
    }

    fn wait_for<T>(mut probe: impl FnMut() -> Option<T>) -> T {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(value) = probe() {
                return value;
            }
            assert!(std::time::Instant::now() < deadline, "timed out");
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    #[test]
    fn effects_pick_monitors_and_keep_the_screen_shape() {
        let directory =
            std::env::temp_dir().join(format!("snailxr-menu-desk-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir_all(&directory).unwrap();
        let desktop = crate::desktop::DesktopHandle::default();
        desktop.begin_session(true);
        desktop.set_monitors(vec![crate::desktop::DesktopMonitor {
            id: 80,
            name: "DP-1".into(),
            width: 1_920,
            height: 1_080,
            refresh_millihz: 144_000,
        }]);
        let links = MenuLinks {
            connection: ConnectionStatusHandle::new(None),
            remote: RemoteSettingsHandle::default(),
            target: ServerTargetHandle::new(None),
            discovery: None,
            video: None,
            desktop: Some(desktop.clone()),
        };
        let mut live = Live::new(links.clone());
        let mut model = MenuModel::default();
        assert!(live.moved() && live.refresh(&mut model));
        assert_eq!(model.desktop.view.monitors.len(), 1);
        assert!(!live.moved());

        let (sender, events) = mpsc::channel();
        let mut settings = QuestSettings::default();
        let mut effects = Effects {
            events: &sender,
            links: Some(&links),
            settings: &mut settings,
            settings_dir: Some(&directory),
        };
        model.desktop.layout.distance_m = 2.04;
        model.desktop.layout.curved = false;
        effects.apply(
            &mut model,
            ScreenActions {
                desktop_source: Some(80),
                desktop_layout_changed: true,
                desktop_recenter: true,
                ..ScreenActions::default()
            },
        );
        assert_eq!(desktop.take_selection(), Some(80));
        let Ok(MenuEvent::DesktopLayout(layout)) = events.try_recv() else {
            panic!("layout event");
        };
        assert!(!layout.curved && (layout.distance_m - 2.04).abs() < 1e-6);
        assert_eq!(events.try_recv(), Ok(MenuEvent::DesktopRecenter));
        let saved = settings::load_settings(&directory).unwrap().parsed.settings;
        assert_eq!(saved.desktop.distance_dm, 20);
        assert!(!saved.desktop.curved);
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn brightness_is_sent_while_dragging_and_saved_once_released() {
        let directory =
            std::env::temp_dir().join(format!("snailxr-menu-bright-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir_all(&directory).unwrap();
        let (sender, events) = mpsc::channel();
        let mut settings = QuestSettings::default();
        let mut effects = Effects {
            events: &sender,
            links: None,
            settings: &mut settings,
            settings_dir: Some(&directory),
        };
        let mut model = MenuModel::default();
        let moved = ScreenActions {
            brightness_changed: true,
            ..ScreenActions::default()
        };
        for percent in [85.0, 70.0, 55.0] {
            model.brightness = percent;
            effects.apply(&mut model, moved);
            effects.save_brightness(&mut model, true);
            assert_eq!(
                events.try_recv(),
                Ok(MenuEvent::Brightness(
                    crate::settings::Brightness::from_percent(percent).unwrap()
                ))
            );
        }
        // Nothing written while the trigger still drags the slider.
        assert!(!directory.join(settings::SETTINGS_FILE_NAME).exists());
        effects.save_brightness(&mut model, false);
        assert!(!model.brightness_unsaved);
        let saved = settings::load_settings(&directory).unwrap().parsed.settings;
        assert_eq!(saved.brightness.percent(), 55.0);
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn thread_saves_brightness_on_release_reset_and_shutdown() {
        let directory =
            std::env::temp_dir().join(format!("snailxr-menu-bright-thread-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir_all(&directory).unwrap();
        let settings_file = directory.join(settings::SETTINGS_FILE_NAME);
        let drag_to = Point::new(598.0, 182.0);
        let reset = Point::new(1026.0, 260.0);

        let renderer = MenuRenderer::spawn(RendererSetup {
            settings: QuestSettings::default(),
            settings_dir: Some(directory.clone()),
            links: None,
            open_at_start: false,
            battery: None,
        })
        .unwrap();
        let first = wait_for(|| renderer.panel_image());
        assert_eq!(first.revision, 1);
        renderer.set_rocio(true);
        renderer.set_visible(true);
        renderer.select_bubble(Bubble::Settings);
        wait_for(|| renderer.panel_image().filter(|img| img.revision > 1));

        // Open the Brightness sub-tab in the Settings lens header.
        let brightness_tab = Some(Point::new(972.0, 94.0));
        for primary in [true, false] {
            renderer.send_pointer(PointerInput {
                position: brightness_tab,
                primary,
                scroll: 0.0,
            });
        }

        // Drag to 20 % with trigger held: event fires live, file is not written yet.
        renderer.send_pointer(PointerInput {
            position: Some(drag_to),
            primary: true,
            scroll: 0.0,
        });
        assert_eq!(
            wait_for(|| renderer.try_event()),
            MenuEvent::Brightness(crate::settings::Brightness::from_percent(20.0).unwrap())
        );
        assert!(!settings_file.exists());

        // Releasing the trigger flushes the save without needing another frame.
        renderer.send_pointer(PointerInput {
            position: Some(drag_to),
            primary: false,
            scroll: 0.0,
        });
        let saved = wait_for(|| {
            settings::load_settings(&directory)
                .ok()
                .map(|loaded| loaded.parsed.settings)
                .filter(|s| (s.brightness.percent() - 20.0).abs() < 1e-4)
        });
        assert_eq!(saved.brightness.percent(), 20.0);

        // Clicking Reset emits 100 % and saves without another frame.
        for primary in [true, false] {
            renderer.send_pointer(PointerInput {
                position: Some(reset),
                primary,
                scroll: 0.0,
            });
        }
        assert_eq!(
            wait_for(|| renderer.try_event()),
            MenuEvent::Brightness(crate::settings::Brightness::from_percent(100.0).unwrap())
        );
        let saved = wait_for(|| {
            settings::load_settings(&directory)
                .ok()
                .map(|loaded| loaded.parsed.settings)
                .filter(|s| (s.brightness.percent() - 100.0).abs() < 1e-4)
        });
        assert_eq!(saved.brightness.percent(), 100.0);

        // Shutting down the menu thread while dragging still persists the latest brightness.
        renderer.send_pointer(PointerInput {
            position: Some(drag_to),
            primary: true,
            scroll: 0.0,
        });
        assert_eq!(
            wait_for(|| renderer.try_event()),
            MenuEvent::Brightness(crate::settings::Brightness::from_percent(20.0).unwrap())
        );
        drop(renderer);
        let saved = settings::load_settings(&directory).unwrap().parsed.settings;
        assert_eq!(saved.brightness.percent(), 20.0);
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn effects_switch_pcs_and_remember_them() {
        use crate::settings::ServerEndpoints;
        let directory =
            std::env::temp_dir().join(format!("snailxr-menu-fx-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir_all(&directory).unwrap();
        let links = MenuLinks {
            connection: ConnectionStatusHandle::new(None),
            remote: RemoteSettingsHandle::default(),
            target: ServerTargetHandle::new(None),
            discovery: None,
            video: None,
            desktop: None,
        };
        let (sender, events) = mpsc::channel();
        let mut settings = QuestSettings::default();
        let mut model = MenuModel::default();
        let mut effects = Effects {
            events: &sender,
            links: Some(&links),
            settings: &mut settings,
            settings_dir: Some(&directory),
        };
        let desk = ServerEndpoints::with_default_ports("10.0.0.5".parse().unwrap());
        effects.apply(
            &mut model,
            ScreenActions {
                connect: Some(ConnectRequest {
                    endpoints: desk,
                    server_id: Some([3; 16]),
                }),
                refresh_hz: Some(90.0),
                ..ScreenActions::default()
            },
        );
        assert_eq!(links.target.get().1, Some(desk));
        assert_eq!(events.try_recv(), Ok(MenuEvent::RefreshRate(90.0)));
        let saved = settings::load_settings(&directory).unwrap().parsed.settings;
        assert_eq!(saved.server, Some(desk));
        assert_eq!(saved.server_id, Some([3; 16]));
        assert_eq!(saved.refresh_hz, Some(90));

        // Disconnect keeps the PC remembered; edits without a session are
        // dropped instead of waiting forever.
        effects.apply(
            &mut model,
            ScreenActions {
                disconnect: true,
                ..ScreenActions::default()
            },
        );
        assert_eq!(links.target.get().1, None);
        assert_eq!(model.connect.remembered, Some(desk));
        assert!(!model.remote.has_edits(), "REFRESH_HZ needs a PC snapshot");

        // The remembered PC answers from a new address while retrying.
        effects.connect(
            &mut model,
            ConnectRequest {
                endpoints: desk,
                server_id: None,
            },
        );
        assert_eq!(
            model.connect.remembered_id,
            Some([3; 16]),
            "same PC keeps its id"
        );
        let moved = ServerEndpoints::with_default_ports("10.0.0.9".parse().unwrap());
        model.connect.servers = vec![crate::discovery::DiscoveredServer {
            name: "desk".to_owned(),
            server_id: [3; 16],
            endpoints: moved,
            window: snail_protocol::ProtocolWindow::current(),
            protocol: Some(snail_protocol::ProtocolVersion::new(0, 7)),
            busy: false,
            last_seen: Instant::now(),
        }];
        effects.follow_moved_server(&mut model);
        assert_eq!(links.target.get().1, Some(moved));
        assert_eq!(effects.settings.server, Some(moved));
        std::fs::remove_dir_all(&directory).unwrap();
    }

    #[test]
    fn thread_prerenders_reacts_and_saves_preferences() {
        let directory = std::env::temp_dir().join(format!("snailxr-menu-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir_all(&directory).unwrap();
        let renderer = MenuRenderer::spawn(RendererSetup {
            settings: QuestSettings::default(),
            settings_dir: Some(directory.clone()),
            links: None,
            open_at_start: false,
            battery: None,
        })
        .unwrap();
        // Painted before the menu is ever shown.
        let first = wait_for(|| renderer.panel_image());
        assert_eq!(first.revision, 1);
        assert_eq!((first.width, first.height), (PANEL_WIDTH, PANEL_HEIGHT));
        assert_eq!(first.rgba.len(), (PANEL_WIDTH * PANEL_HEIGHT * 4) as usize);

        // Click the ✕: a Close event comes back.
        renderer.set_visible(true);
        let close = Some(Point::new(1280.0 - 24.0 - 32.0, 24.0 + 32.0));
        for primary in [true, false] {
            renderer.send_pointer(PointerInput {
                position: close,
                primary,
                scroll: 0.0,
            });
        }
        assert_eq!(wait_for(|| renderer.try_event()), MenuEvent::Close);
        assert!(wait_for(|| renderer.panel_image().filter(|i| i.revision > 1)).revision > 1);

        // Ring requests produce ring images tagged with their step.
        renderer.request_ring(Some(12));
        let (step, ring) = wait_for(|| renderer.ring_image());
        assert_eq!((step, ring.width, ring.height), (12, RING_SIZE, RING_SIZE));

        // Open General (last tab: sidebar rows of 64 px from y=112).
        let last_tab = (Tab::SIDEBAR - 1) as f32;
        let general = Some(Point::new(100.0, 112.0 + 64.0 * last_tab + 24.0));
        for primary in [true, false] {
            renderer.send_pointer(PointerInput {
                position: general,
                primary,
                scroll: 0.0,
            });
        }
        // Drag the hold slider to the far right: event + saved file.
        // Content starts at (288, 112), 968 px wide. The slider fills the
        // right half of the first row (label 40 + selector 56), bottom
        // aligned: y=125..208, its track in the lower half.
        let slider_y = 125.0 + 62.0;
        let start = Some(Point::new(1000.0, slider_y));
        let end = Some(Point::new(1250.0, slider_y));
        for (position, primary) in [(start, true), (end, true), (end, false)] {
            renderer.send_pointer(PointerInput {
                position,
                primary,
                scroll: 0.0,
            });
        }
        let hold = wait_for(|| match renderer.try_event() {
            Some(MenuEvent::HoldChanged(hold)) => Some(hold),
            _ => None,
        });
        assert!(hold.seconds() > 3.0, "{hold:?}");
        let saved = wait_for(|| {
            settings::load_settings(&directory)
                .ok()
                .filter(|loaded| loaded.parsed.settings.menu_hold.seconds() > 3.0)
        });
        assert_eq!(saved.parsed.settings.server, None);

        // Pick «Cream & bubbles» (third card of the picker at y=262..386)
        // and «Always» for the watch (first selector row, y=404..460).
        let click = |point: Point| {
            for primary in [true, false] {
                renderer.send_pointer(PointerInput {
                    position: Some(point),
                    primary,
                    scroll: 0.0,
                });
            }
        };
        let card = (968.0 - 12.0 * 3.0) / 4.0;
        click(Point::new(288.0 + (card + 12.0) * 2.0 + card * 0.5, 324.0));
        let appearance = wait_for(|| match renderer.try_event() {
            Some(MenuEvent::Appearance(appearance)) => Some(appearance),
            _ => None,
        });
        assert_eq!(appearance, Appearance::CreamBubbles);
        click(Point::new(288.0 + 300.0 + (968.0 - 300.0) * 0.5, 432.0));
        let watch = wait_for(|| match renderer.try_event() {
            Some(MenuEvent::Watch(watch)) => Some(watch),
            _ => None,
        });
        assert_eq!(watch.mode, settings::WatchMode::Always);
        let saved = wait_for(|| {
            settings::load_settings(&directory).ok().filter(|loaded| {
                loaded.parsed.settings.appearance == Appearance::CreamBubbles
                    && loaded.parsed.settings.watch.mode == settings::WatchMode::Always
            })
        });
        assert!(saved.parsed.settings.menu_hold.seconds() > 3.0);
        drop(renderer);
        std::fs::remove_dir_all(&directory).unwrap();
    }
}
