//! What the menu screens show and edit (UX-9), independent of drawing so it
//! is tested on its own.
//!
//! The PC's settings are shown as three layers: the latest snapshot, the
//! update in flight and the user's local edits not sent yet. A slider being
//! dragged only edits locally; the render thread sends the edits as one
//! batch once the trigger is released and no other update is in flight.

use std::net::{IpAddr, Ipv4Addr};

use snail_openxr_client::DisplayRefresh;
use snail_protocol::{
    SettingDescriptor, SettingEntry, SettingId, SettingOutcome, SettingRange, SettingValue,
    MAX_UPDATE_SETTINGS,
};
use snail_ui::{Appearance, Language, TextId, ToastKind};

use super::screen::MenuStatus;
use crate::connection::ConnectionPhase;
use crate::discovery::DiscoveredServer;
use crate::remote_settings::RemoteSettings;
use crate::settings::{
    Brightness, ClockFormat, MenuHold, ServerEndpoints, WatchHand, WatchMode, WatchSettings,
};

/// Menu pages, in sidebar order.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Tab {
    Connect,
    Stream,
    Audio,
    Display,
    Desktop,
    Stats,
    Connection,
    General,
    /// Second sub-tab of the Settings drop: VR brightness (brightness plan).
    /// Lens only; the flat panel shows the slider on General.
    Brightness,
}

impl Tab {
    pub(crate) const ALL: [Self; 9] = [
        Self::Connect,
        Self::Stream,
        Self::Audio,
        Self::Display,
        Self::Desktop,
        Self::Stats,
        Self::Connection,
        Self::General,
        Self::Brightness,
    ];
    /// Tabs of the flat panel's sidebar: every tab but [`Self::Brightness`].
    pub(crate) const SIDEBAR: usize = 8;

    pub(crate) const fn label(self) -> TextId {
        match self {
            Self::Connect => TextId::TabConnect,
            Self::Stream => TextId::TabStream,
            Self::Audio => TextId::TabAudio,
            Self::Display => TextId::TabDisplay,
            Self::Desktop => TextId::TabDesktop,
            Self::Stats => TextId::TabStats,
            Self::Connection => TextId::TabConnection,
            Self::General => TextId::TabGeneral,
            Self::Brightness => TextId::TabBrightness,
        }
    }
}

pub(crate) const LANGUAGES: [Language; 2] = [Language::English, Language::Spanish];

/// One stream-quality preset.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Preset {
    pub name: TextId,
    pub eye_width: u32,
    pub eye_height: u32,
    pub bitrate_kbps: u32,
    /// Server `RESAMPLE` option: 0 Lanczos, 1 bilinear + CAS, 2 bilinear, 3 SGSR.
    pub resample: u8,
}

/// Low → Ultra. "High" is what `snail-server serve` starts with.
pub(crate) const PRESETS: [Preset; 4] = [
    Preset {
        name: TextId::PresetLow,
        eye_width: 1_280,
        eye_height: 1_440,
        bitrate_kbps: 30_000,
        resample: 1,
    },
    Preset {
        name: TextId::PresetMedium,
        eye_width: 1_440,
        eye_height: 1_616,
        bitrate_kbps: 50_000,
        resample: 0,
    },
    Preset {
        name: TextId::PresetHigh,
        eye_width: 1_600,
        eye_height: 1_792,
        bitrate_kbps: 70_000,
        resample: 0,
    },
    Preset {
        name: TextId::PresetUltra,
        eye_width: 1_824,
        eye_height: 2_048,
        bitrate_kbps: 90_000,
        resample: 0,
    },
];

impl Preset {
    fn entries(self) -> [SettingEntry; 4] {
        let entry = |id, value| SettingEntry { id, value };
        [
            entry(SettingId::EYE_WIDTH, SettingValue::U32(self.eye_width)),
            entry(SettingId::EYE_HEIGHT, SettingValue::U32(self.eye_height)),
            entry(
                SettingId::BITRATE_KBPS,
                SettingValue::U32(self.bitrate_kbps),
            ),
            entry(SettingId::RESAMPLE, SettingValue::Enum(self.resample)),
        ]
    }
}

/// Whether the Stream page can edit anything.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum RemoteAvailability {
    /// No session with a PC.
    NotConnected,
    /// The PC negotiated a protocol without settings (v0.5/v0.6).
    PcTooOld,
    /// Waiting for the first snapshot.
    Loading,
    Ready,
}

/// The PC's settings as the menu shows them.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct RemoteControls {
    pub settings: RemoteSettings,
    edits: Vec<SettingEntry>,
}

impl RemoteControls {
    pub(crate) fn availability(&self, status: &MenuStatus) -> RemoteAvailability {
        let established = matches!(
            status,
            MenuStatus::Connection(status) if matches!(
                status.phase,
                ConnectionPhase::SyncingClock
                    | ConnectionPhase::WaitingForStream
                    | ConnectionPhase::Streaming
            )
        );
        if !established {
            RemoteAvailability::NotConnected
        } else if !self.settings.available {
            RemoteAvailability::PcTooOld
        } else if self.settings.snapshot.is_none() {
            RemoteAvailability::Loading
        } else {
            RemoteAvailability::Ready
        }
    }

    pub(crate) fn descriptor(&self, id: SettingId) -> Option<&SettingDescriptor> {
        self.settings.snapshot.as_ref()?.get(id)
    }

    /// Local edit, else the value in flight, else the PC's value.
    pub(crate) fn value(&self, id: SettingId) -> Option<SettingValue> {
        let find = |entries: &[SettingEntry]| {
            entries
                .iter()
                .find(|entry| entry.id == id)
                .map(|entry| entry.value)
        };
        find(&self.edits)
            .or_else(|| {
                self.settings
                    .pending
                    .as_ref()
                    .and_then(|pending| find(&pending.changes))
            })
            .or_else(|| self.descriptor(id).map(|descriptor| descriptor.value))
    }

    pub(crate) fn u32(&self, id: SettingId) -> Option<u32> {
        match self.value(id)? {
            SettingValue::U32(value) => Some(value),
            _ => None,
        }
    }

    pub(crate) fn bool(&self, id: SettingId) -> Option<bool> {
        match self.value(id)? {
            SettingValue::Bool(value) => Some(value),
            _ => None,
        }
    }

    pub(crate) fn choice(&self, id: SettingId) -> Option<u8> {
        match self.value(id)? {
            SettingValue::Enum(value) => Some(value),
            _ => None,
        }
    }

    /// Integer range of `id` as advertised by the PC.
    pub(crate) fn u32_range(&self, id: SettingId) -> Option<(u32, u32, u32)> {
        match self.descriptor(id)?.range {
            SettingRange::U32 {
                minimum,
                maximum,
                step,
            } => Some((minimum, maximum, step)),
            _ => None,
        }
    }

    /// Records a local edit. Integers are snapped and clamped to the PC's
    /// range; values the PC does not expose or of another kind are dropped.
    /// Returns whether anything changed.
    pub(crate) fn edit(&mut self, id: SettingId, value: SettingValue) -> bool {
        let Some(descriptor) = self.descriptor(id) else {
            return false;
        };
        let value = match (descriptor.range, value) {
            (
                SettingRange::U32 {
                    minimum,
                    maximum,
                    step,
                },
                SettingValue::U32(value),
            ) => {
                // Stay on the PC's grid: `maximum` itself may be off it.
                let step = step.max(1);
                let span = maximum.saturating_sub(minimum);
                let top = minimum.saturating_add(span / step * step);
                let offset = value.clamp(minimum, top) - minimum;
                let snapped = minimum.saturating_add(offset.saturating_add(step / 2) / step * step);
                SettingValue::U32(snapped.clamp(minimum, top))
            }
            (range, value) if range.contains(value) => value,
            _ => return false,
        };
        if self.value(id) == Some(value) {
            return false;
        }
        if let Some(entry) = self.edits.iter_mut().find(|entry| entry.id == id) {
            entry.value = value;
        } else if self.edits.len() < MAX_UPDATE_SETTINGS {
            self.edits.push(SettingEntry { id, value });
        } else {
            return false;
        }
        true
    }

    pub(crate) fn has_edits(&self) -> bool {
        !self.edits.is_empty()
    }

    /// Hands the edits to the sender. Edits equal to the PC's value are
    /// dropped (dragging back to the start sends nothing).
    pub(crate) fn take_edits(&mut self) -> Vec<SettingEntry> {
        let mut edits = std::mem::take(&mut self.edits);
        edits.retain(|entry| {
            self.descriptor(entry.id)
                .is_none_or(|descriptor| descriptor.value != entry.value)
        });
        edits
    }

    /// Puts back edits the PC could not take yet (another update in flight).
    pub(crate) fn restore_edits(&mut self, edits: Vec<SettingEntry>) {
        for entry in edits {
            if !self.edits.iter().any(|edit| edit.id == entry.id) {
                self.edits.push(entry);
            }
        }
    }

    pub(crate) fn discard_edits(&mut self) {
        self.edits.clear();
    }

    /// Index into [`PRESETS`] matching the shown values; `None` is "Custom".
    pub(crate) fn preset(&self) -> Option<usize> {
        PRESETS.iter().position(|preset| {
            preset
                .entries()
                .iter()
                .all(|entry| self.value(entry.id) == Some(entry.value))
        })
    }

    /// Edits towards `PRESETS[index]`, clamped to what the PC accepts.
    pub(crate) fn apply_preset(&mut self, index: usize) -> bool {
        let Some(preset) = PRESETS.get(index) else {
            return false;
        };
        let mut changed = false;
        for entry in preset.entries() {
            changed |= self.edit(entry.id, entry.value);
        }
        changed
    }

    /// What the last update did, for the notice under the controls.
    pub(crate) fn notice(&self) -> Option<(ToastKind, TextId)> {
        if self.has_edits() || self.settings.pending.is_some() {
            return Some((ToastKind::Info, TextId::Applying));
        }
        let result = self.settings.last_result.as_ref()?;
        let worst = result
            .results
            .iter()
            .map(|result| match result.outcome {
                SettingOutcome::Rejected(_) => (3, ToastKind::Warning, TextId::ChangeRejected),
                SettingOutcome::Stale => (3, ToastKind::Warning, TextId::ChangeStale),
                SettingOutcome::Unsupported => (2, ToastKind::Warning, TextId::NotSupportedByPc),
                SettingOutcome::NextLaunch => (1, ToastKind::Info, TextId::AppliesNextServerStart),
                SettingOutcome::RestartsStream => (1, ToastKind::Info, TextId::RestartsStream),
                SettingOutcome::Applied => (0, ToastKind::Info, TextId::Applied),
            })
            .max_by_key(|(rank, _, _)| *rank)?;
        Some((worst.1, worst.2))
    }
}

/// Parses the Manual IP keypad text: a unicast IPv4 address, default ports.
pub(crate) fn parse_manual_ip(text: &str) -> Option<ServerEndpoints> {
    let ip: Ipv4Addr = text.parse().ok()?;
    let usable =
        !(ip.is_unspecified() || ip.is_broadcast() || ip.is_multicast() || ip.octets()[0] == 0);
    usable.then(|| ServerEndpoints::with_default_ports(IpAddr::V4(ip)))
}

/// The Connect page.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct ConnectModel {
    /// PCs found on the LAN, compatible ones first.
    pub servers: Vec<DiscoveredServer>,
    /// The PC the worker is aimed at.
    pub target: Option<ServerEndpoints>,
    /// Last PC chosen (kept after Disconnect).
    pub remembered: Option<ServerEndpoints>,
    pub remembered_id: Option<[u8; 16]>,
    pub autoconnect: bool,
    /// Keypad text while the Manual IP page is open.
    pub manual: Option<String>,
    pub manual_invalid: bool,
}

impl ConnectModel {
    /// Discovered PC at the remembered id, when its address changed: the
    /// PC got a new IP from DHCP and should be followed there.
    pub(crate) fn moved_remembered_server(&self) -> Option<&DiscoveredServer> {
        let id = self.remembered_id?;
        self.servers.iter().find(|server| {
            server.server_id == id
                && server.protocol.is_some()
                && Some(server.endpoints) != self.remembered
        })
    }

    /// Name of `endpoints` when a discovered PC has them.
    pub(crate) fn name_of(&self, endpoints: ServerEndpoints) -> Option<&str> {
        self.servers
            .iter()
            .find(|server| server.endpoints == endpoints)
            .map(|server| server.name.as_str())
    }
}

/// A PC to connect to.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct ConnectRequest {
    pub endpoints: ServerEndpoints,
    pub server_id: Option<[u8; 16]>,
}

/// Live numbers for the Stats page.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct StatsView {
    pub resolution: Option<(u32, u32)>,
    pub codec: Option<&'static str>,
    pub frames_per_second: Option<f32>,
    /// Head pose age when the frame is shown (render + network + decode).
    pub latency_ms: Option<(f32, f32)>,
    /// Frames that arrived too late to be shown, since the last sample.
    pub late_frames: u64,
    pub round_trip_ms: Option<f32>,
}

/// Pulso's wave (HUD-5): the latency p50 of the last 45 s, one sample per
/// stats interval (0.5 s), oldest first. `None` marks a sample without a
/// stream, drawn as a gap.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct LatencyHistory {
    samples: std::collections::VecDeque<Option<f32>>,
}

impl LatencyHistory {
    /// Adds the newest sample; the oldest falls off after
    /// [`snail_ui::LATENCY_WINDOW`].
    pub(crate) fn push(&mut self, sample: Option<f32>) {
        if self.samples.len() == snail_ui::LATENCY_WINDOW {
            self.samples.pop_front();
        }
        self.samples.push_back(sample);
    }

    /// The samples, oldest first.
    pub(crate) fn samples(&self) -> Vec<Option<f32>> {
        self.samples.iter().copied().collect()
    }
}

/// Counters from one sample of the video handoff.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct StatsSample {
    pub at_seconds: f64,
    pub presented: u64,
    pub late_drops: u64,
}

/// Turns two samples into rates: frames shown per second and late frames.
pub(crate) fn rates(previous: StatsSample, now: StatsSample) -> (Option<f32>, u64) {
    let elapsed = now.at_seconds - previous.at_seconds;
    let late = now.late_drops.saturating_sub(previous.late_drops);
    if elapsed < 0.2 {
        return (None, late);
    }
    let frames = now.presented.saturating_sub(previous.presented);
    (Some((frames as f64 / elapsed) as f32), late)
}

/// Everything the screens show and edit.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct MenuModel {
    pub tab: usize,
    pub status: MenuStatus,
    /// Index into [`LANGUAGES`].
    pub language: usize,
    pub hold_seconds: f32,
    pub connect: ConnectModel,
    pub remote: RemoteControls,
    /// Headset refresh rates (empty without `XR_FB_display_refresh_rate`).
    pub display_refresh: DisplayRefresh,
    /// 0 nominal, 1 headset.
    pub optics: usize,
    /// Optics chosen at startup; a different choice needs a restart.
    pub startup_optics: usize,
    pub stats: StatsView,
    /// The latency over the last 45 s, sampled even while the menu is
    /// closed so Pulso opens with its wave.
    pub latency_history: LatencyHistory,
    pub desktop: DesktopModel,
    /// «Rocío» layout (BUB-6): the screen is the lens of the active drop.
    /// `false` is the UX-9 sidebar panel, also the plan B without the GPU
    /// «Gota» layer.
    pub rocio: bool,
    /// Index into [`Appearance::ALL`] (BUB-8).
    pub appearance: usize,
    /// Indexes into [`WatchMode::ALL`], [`WatchHand::ALL`] and
    /// [`ClockFormat::ALL`]: the watch selectors of Settings.
    pub watch_mode: usize,
    pub watch_hand: usize,
    pub clock: usize,
    /// The drops stop floating and bouncing (HUD-8).
    pub reduce_motion: bool,
    /// VR brightness in percent, 20–100 (brightness plan).
    pub brightness: f32,
    /// The brightness changed and is not saved yet: it is saved once the
    /// trigger dragging the slider is released.
    pub brightness_unsaved: bool,
}

/// The Desktop page (UX-11): the PC's monitors and the screen's shape.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct DesktopModel {
    pub view: crate::desktop::DesktopView,
    pub layout: snail_openxr_client::DesktopLayout,
}

impl Default for MenuModel {
    fn default() -> Self {
        Self {
            tab: 0,
            status: MenuStatus::NotConfigured,
            language: 0,
            hold_seconds: MenuHold::default().seconds(),
            connect: ConnectModel {
                autoconnect: true,
                ..ConnectModel::default()
            },
            remote: RemoteControls::default(),
            display_refresh: DisplayRefresh::default(),
            optics: 1,
            startup_optics: 1,
            stats: StatsView::default(),
            latency_history: LatencyHistory::default(),
            desktop: DesktopModel::default(),
            rocio: false,
            appearance: 0,
            watch_mode: 0,
            watch_hand: 0,
            clock: 0,
            reduce_motion: false,
            brightness: Brightness::default().percent(),
            brightness_unsaved: false,
        }
        .with_watch(WatchSettings::default())
    }
}

impl MenuModel {
    pub(crate) fn ui_language(&self) -> Language {
        LANGUAGES.get(self.language).copied().unwrap_or_default()
    }

    pub(crate) fn menu_hold(&self) -> MenuHold {
        MenuHold::from_seconds(self.hold_seconds).unwrap_or_default()
    }

    pub(crate) fn brightness(&self) -> Brightness {
        Brightness::from_percent(self.brightness).unwrap_or_default()
    }

    pub(crate) fn appearance(&self) -> Appearance {
        Appearance::ALL
            .get(self.appearance)
            .copied()
            .unwrap_or_default()
    }

    pub(crate) fn set_appearance(&mut self, appearance: Appearance) {
        self.appearance = Appearance::ALL
            .iter()
            .position(|other| *other == appearance)
            .unwrap_or(0);
    }

    pub(crate) fn watch(&self) -> WatchSettings {
        let defaults = WatchSettings::default();
        WatchSettings {
            mode: WatchMode::ALL
                .get(self.watch_mode)
                .copied()
                .unwrap_or(defaults.mode),
            hand: WatchHand::ALL
                .get(self.watch_hand)
                .copied()
                .unwrap_or(defaults.hand),
            clock: ClockFormat::ALL
                .get(self.clock)
                .copied()
                .unwrap_or(defaults.clock),
        }
    }

    /// The model with the watch selectors on `watch`.
    pub(crate) fn with_watch(mut self, watch: WatchSettings) -> Self {
        let index = |found: Option<usize>| found.unwrap_or(0);
        self.watch_mode = index(WatchMode::ALL.iter().position(|m| *m == watch.mode));
        self.watch_hand = index(WatchHand::ALL.iter().position(|h| *h == watch.hand));
        self.clock = index(ClockFormat::ALL.iter().position(|c| *c == watch.clock));
        self
    }

    pub(crate) fn current_tab(&self) -> Tab {
        Tab::ALL.get(self.tab).copied().unwrap_or(Tab::Connect)
    }
}

/// What the user did during one interact pass that the render thread acts
/// on. Edits of the PC's settings go straight into [`RemoteControls`].
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct ScreenActions {
    pub close: bool,
    pub language_changed: bool,
    pub hold_changed: bool,
    /// Another appearance was picked in Settings (BUB-8).
    pub appearance_changed: bool,
    /// A watch selector changed in Settings (BUB-8).
    pub watch_changed: bool,
    /// «Reduce motion» was switched in Settings (HUD-8).
    pub motion_changed: bool,
    /// The VR brightness slider moved (brightness plan).
    pub brightness_changed: bool,
    pub connect: Option<ConnectRequest>,
    pub disconnect: bool,
    pub autoconnect_changed: bool,
    /// Headset refresh rate picked on the Display page.
    pub refresh_hz: Option<f32>,
    pub optics_changed: bool,
    pub tab_changed: bool,
    /// Monitor picked on the Desktop page.
    pub desktop_source: Option<u32>,
    /// Distance, width or shape of the desktop screen changed.
    pub desktop_layout_changed: bool,
    pub desktop_recenter: bool,
    /// Toggle the in-VR virtual desktop overlay (`DESKTOP_OVERLAY_V1`).
    pub toggle_vr_desktop: bool,
    /// Toggle the virtual keyboard anchored below the desktop screen (`KEYBOARD_V1`).
    pub toggle_keyboard: bool,
}

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;
    use std::time::Instant;

    use snail_protocol::{ProtocolVersion, ProtocolWindow, SettingApply, SettingResult};

    use super::*;
    use crate::connection::ConnectionStatus;
    use crate::remote_settings::{PendingUpdate, RemoteSnapshot, UpdateResult};

    fn descriptor(id: SettingId, value: SettingValue, range: SettingRange) -> SettingDescriptor {
        SettingDescriptor {
            id,
            value,
            range,
            apply: SettingApply::Live,
        }
    }

    fn server_snapshot() -> RemoteSettings {
        let u32_range = |minimum, maximum, step| SettingRange::U32 {
            minimum,
            maximum,
            step,
        };
        RemoteSettings {
            available: true,
            snapshot: Some(RemoteSnapshot {
                revision: 3,
                settings: vec![
                    descriptor(
                        SettingId::BITRATE_KBPS,
                        SettingValue::U32(70_000),
                        u32_range(1_000, 100_000, 1_000),
                    ),
                    descriptor(
                        SettingId::EYE_WIDTH,
                        SettingValue::U32(1_600),
                        u32_range(256, 1_800, 16),
                    ),
                    descriptor(
                        SettingId::EYE_HEIGHT,
                        SettingValue::U32(1_792),
                        u32_range(256, 2_560, 16),
                    ),
                    descriptor(
                        SettingId::RESAMPLE,
                        SettingValue::Enum(0),
                        SettingRange::Enum { options: 3 },
                    ),
                    descriptor(SettingId::ABR, SettingValue::Bool(true), SettingRange::Bool),
                ],
            }),
            pending: None,
            last_result: None,
            streamers: Default::default(),
        }
    }

    fn controls() -> RemoteControls {
        RemoteControls {
            settings: server_snapshot(),
            ..RemoteControls::default()
        }
    }

    #[test]
    fn edits_snap_clamp_and_shadow_the_snapshot() {
        let mut remote = controls();
        assert_eq!(remote.preset(), Some(2), "serve defaults are High");
        assert!(remote.edit(SettingId::BITRATE_KBPS, SettingValue::U32(45_400)));
        assert_eq!(remote.u32(SettingId::BITRATE_KBPS), Some(45_000));
        assert!(remote.edit(SettingId::BITRATE_KBPS, SettingValue::U32(500_000)));
        assert_eq!(remote.u32(SettingId::BITRATE_KBPS), Some(100_000));
        assert!(!remote.edit(SettingId::BITRATE_KBPS, SettingValue::U32(100_000)));
        assert!(
            !remote.edit(SettingId::ABR, SettingValue::U32(1)),
            "wrong kind"
        );
        assert!(
            !remote.edit(SettingId::CODEC, SettingValue::Enum(1)),
            "not exposed"
        );
        assert_eq!(remote.preset(), None, "custom");

        // Dragging back to the PC's value sends nothing.
        remote.edit(SettingId::BITRATE_KBPS, SettingValue::U32(70_000));
        assert!(remote.take_edits().is_empty());
    }

    #[test]
    fn presets_are_detected_and_clamped_to_the_pc() {
        let mut remote = controls();
        assert!(remote.apply_preset(0));
        assert_eq!(remote.preset(), Some(0));
        let edits = remote.take_edits();
        assert_eq!(edits.len(), 4);
        // Ultra asks 1824 px but this PC stops at 1800 → custom, clamped.
        remote.apply_preset(3);
        assert_eq!(remote.u32(SettingId::EYE_WIDTH), Some(1_792));
        assert_eq!(remote.preset(), None);
        assert!(!remote.apply_preset(9));
    }

    #[test]
    fn in_flight_values_show_until_answered() {
        let mut remote = controls();
        remote.edit(SettingId::ABR, SettingValue::Bool(false));
        let edits = remote.take_edits();
        assert_eq!(remote.bool(SettingId::ABR), Some(true), "taken, not sent");
        remote.restore_edits(edits.clone());
        assert_eq!(remote.bool(SettingId::ABR), Some(false));
        remote.take_edits();
        remote.settings.pending = Some(PendingUpdate {
            request: 1,
            base_revision: 3,
            changes: edits.clone(),
            sent_as: None,
        });
        assert_eq!(remote.bool(SettingId::ABR), Some(false));
        assert_eq!(remote.notice(), Some((ToastKind::Info, TextId::Applying)));
        remote.settings.pending = None;
        remote.settings.last_result = Some(UpdateResult {
            request: 1,
            revision: 3,
            results: vec![
                SettingResult {
                    id: SettingId::ABR,
                    outcome: SettingOutcome::Rejected(snail_protocol::RejectReason::Conflict),
                },
                SettingResult {
                    id: SettingId::BITRATE_KBPS,
                    outcome: SettingOutcome::Applied,
                },
            ],
        });
        assert_eq!(remote.bool(SettingId::ABR), Some(true), "back to the PC");
        assert_eq!(
            remote.notice(),
            Some((ToastKind::Warning, TextId::ChangeRejected))
        );
    }

    #[test]
    fn availability_follows_the_session() {
        let mut remote = controls();
        let mut status = ConnectionStatus {
            phase: ConnectionPhase::Retrying,
            ..ConnectionStatus::default()
        };
        let availability = |remote: &RemoteControls, status: &ConnectionStatus| {
            remote.availability(&MenuStatus::Connection(status.clone()))
        };
        assert_eq!(
            availability(&remote, &status),
            RemoteAvailability::NotConnected
        );
        status.phase = ConnectionPhase::Streaming;
        assert_eq!(availability(&remote, &status), RemoteAvailability::Ready);
        remote.settings.snapshot = None;
        assert_eq!(availability(&remote, &status), RemoteAvailability::Loading);
        remote.settings.available = false;
        assert_eq!(availability(&remote, &status), RemoteAvailability::PcTooOld);
        assert_eq!(
            remote.availability(&MenuStatus::NotConfigured),
            RemoteAvailability::NotConnected
        );
    }

    #[test]
    fn manual_ip_accepts_unicast_ipv4_only() {
        let parsed = parse_manual_ip("192.168.1.20").unwrap();
        assert_eq!(
            parsed.control,
            "192.168.1.20:39451".parse::<SocketAddr>().unwrap()
        );
        assert_eq!(parsed.realtime.port(), 39_452);
        for bad in [
            "",
            "192.168.1",
            "192.168.1.256",
            "0.0.0.0",
            "255.255.255.255",
            "224.0.0.1",
            "1..2.3",
        ] {
            assert_eq!(parse_manual_ip(bad), None, "{bad}");
        }
    }

    #[test]
    fn remembered_pc_is_followed_to_its_new_address() {
        let old = ServerEndpoints::with_default_ports("10.0.0.5".parse().unwrap());
        let new = ServerEndpoints::with_default_ports("10.0.0.9".parse().unwrap());
        let server = |endpoints, id| DiscoveredServer {
            name: "desk".to_owned(),
            server_id: id,
            endpoints,
            window: ProtocolWindow::current(),
            protocol: Some(ProtocolVersion::new(0, 7)),
            busy: false,
            last_seen: Instant::now(),
        };
        let mut connect = ConnectModel {
            remembered: Some(old),
            remembered_id: Some([7; 16]),
            servers: vec![server(new, [1; 16])],
            ..ConnectModel::default()
        };
        assert!(connect.moved_remembered_server().is_none(), "other PC");
        connect.servers.push(server(new, [7; 16]));
        assert_eq!(
            connect.moved_remembered_server().map(|s| s.endpoints),
            Some(new)
        );
        assert_eq!(connect.name_of(new), Some("desk"));
        connect.remembered = Some(new);
        assert!(connect.moved_remembered_server().is_none(), "already there");
    }

    #[test]
    fn rates_need_a_meaningful_interval() {
        let first = StatsSample {
            at_seconds: 10.0,
            presented: 100,
            late_drops: 2,
        };
        let later = StatsSample {
            at_seconds: 11.0,
            presented: 172,
            late_drops: 5,
        };
        assert_eq!(rates(first, later), (Some(72.0), 3));
        let soon = StatsSample {
            at_seconds: 10.1,
            ..later
        };
        assert_eq!(rates(first, soon), (None, 3));
    }

    #[test]
    fn latency_history_keeps_the_last_45_seconds() {
        let mut history = LatencyHistory::default();
        for index in 0..snail_ui::LATENCY_WINDOW + 10 {
            history.push((index % 7 != 0).then_some(index as f32));
        }
        let samples = history.samples();
        assert_eq!(samples.len(), snail_ui::LATENCY_WINDOW);
        assert_eq!(samples[0], Some(10.0), "the ten oldest fell off");
        assert_eq!(samples.last(), Some(&Some(99.0)));
        assert_eq!(samples[4], None, "gaps stay where they were");
    }
}
