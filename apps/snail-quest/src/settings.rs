//! Versioned user settings of the Quest app (`files/snailxr_settings.conf`).
//!
//! Format: one `key=value` per line, `#` comments and blank lines allowed, and a
//! mandatory `version=` line. Keys this build does not know are **ignored**
//! (reported, never fatal), so a file written by a newer app keeps working
//! after a downgrade. Known keys with invalid values are rejected.
//!
//! The legacy lab file `files/snailxr_m6_endpoints.conf` keeps priority when
//! present, with its strict format unchanged, so existing runbooks behave the
//! same. It additionally accepts the `debug=` line described below. Menu
//! preferences (`language=`, `menu_hold=`, `refresh=`, `desktop_*=`,
//! `appearance=`, `watch=`, `watch_hand=`, `clock=`, `reduce_motion=`, `brightness=`,
//! `space_drag=`) always come from
//! `snailxr_settings.conf`, which is the file the menu writes.
//!
//! ```text
//! version=1
//! server=192.168.1.20          # or control=IP:port + realtime=IP:port
//! video=pcvr-avc-sbs           # synthetic | avc-fixture-sink | avc-native-sink | pcvr-avc-sbs
//! optics=headset               # nominal | headset
//! language=en                  # en | es
//! menu_hold=3.0                # seconds B is held to open/close the menu, 2.0-5.0
//! autoconnect=on               # on | off: connect to server= at startup
//! server_id=0123…cdef          # 32 hex digits: the PC's id from its beacon
//! refresh=90                   # headset refresh rate in Hz (absent: runtime default)
//! desktop_distance=1.5         # desktop screen distance in metres, 0.8-4.0
//! desktop_width=1.8            # desktop screen width in metres, 0.8-5.0
//! desktop_shape=curved         # curved | flat
//! same_frame_ahb=on            # on | off: bounded 2 ms fence wait for same-frame AHB conversion
//! appearance=nacar             # nacar | frutiger_aereo | cream_bubbles | pink_bubblegum (BUB-8)
//! watch=gaze                   # gaze | always | off: when the controller watch shows (BUB-7)
//! watch_hand=right             # right | left: controller wearing the watch
//! clock=24h                    # 24h | 12h: hour format of the watch
//! reduce_motion=on             # on | off: drops stop floating and bouncing (HUD-8)
//! space_drag=off               # on | off: hold Menu and move the controller to drag the
//!                              # VR world (MB-2); local, the PC never sees the switch
//! brightness=60                # 20-100 in steps of 5: % of the VR world, desktop screen
//!                              # and keyboard (the menu and the watch never dim)
//! debug=probes,goo             # comma list; startup codec/native-image probes,
//!                              # «Gota» layer demo + GPU timing (BUB-5)
//! ```

use std::fmt;
use std::io::{self, Read, Write};
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};

use snail_ui::Appearance;

use crate::network::{self, NetworkWorkerConfig, NetworkWorkerError};

/// Current user settings file.
pub(crate) const SETTINGS_FILE_NAME: &str = "snailxr_settings.conf";
/// Lab endpoints file; wins over [`SETTINGS_FILE_NAME`] when present.
pub(crate) const LEGACY_ENDPOINTS_FILE_NAME: &str = "snailxr_m6_endpoints.conf";
/// Format version written by this build.
pub(crate) const SETTINGS_FORMAT_VERSION: u32 = 1;
/// Default SnailXR control (TCP) port used by `server=IP`.
pub(crate) const DEFAULT_CONTROL_PORT: u16 = 39_451;
/// Default SnailXR realtime (UDP) port used by `server=IP`.
pub(crate) const DEFAULT_REALTIME_PORT: u16 = 39_452;

const MAX_SETTINGS_BYTES: u64 = 4_096;
/// Ignored keys kept for the report; the rest are only counted.
const MAX_REPORTED_IGNORED_KEYS: usize = 8;

/// Video path requested from the server.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) enum VideoProfile {
    /// Synthetic lab frames, no decoder.
    Synthetic,
    /// Finite AVC fixture decoded to a local sink.
    AvcFixtureSink,
    /// AVC/HEVC decoded to native images.
    AvcNativeSink,
    /// Stereo side-by-side PCVR stream (the product path).
    #[default]
    PcvrAvcSbs,
}

impl VideoProfile {
    const fn legacy_name(self) -> Option<&'static str> {
        match self {
            Self::Synthetic => None,
            Self::AvcFixtureSink => Some("avc-fixture-sink"),
            Self::AvcNativeSink => Some("avc-native-sink"),
            Self::PcvrAvcSbs => Some("pcvr-avc-sbs"),
        }
    }

    const fn name(self) -> &'static str {
        match self.legacy_name() {
            Some(name) => name,
            None => "synthetic",
        }
    }

    fn parse(value: &str) -> Option<Self> {
        match value {
            "synthetic" => Some(Self::Synthetic),
            "avc-fixture-sink" => Some(Self::AvcFixtureSink),
            "avc-native-sink" => Some(Self::AvcNativeSink),
            "pcvr-avc-sbs" => Some(Self::PcvrAvcSbs),
            _ => None,
        }
    }
}

/// Lens model used to build the projection.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) enum Optics {
    /// Fixed CAL-5 ±0.7 rad field of view.
    Nominal,
    /// Runtime-reported panel field of view.
    #[default]
    Headset,
}

impl Optics {
    const fn name(self) -> &'static str {
        match self {
            Self::Nominal => "nominal",
            Self::Headset => "headset",
        }
    }

    fn parse(value: &str) -> Option<Self> {
        match value {
            "nominal" => Some(Self::Nominal),
            "headset" => Some(Self::Headset),
            _ => None,
        }
    }
}

/// Menu language (D7: English by default).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) enum Language {
    #[default]
    English,
    Spanish,
}

impl Language {
    const fn code(self) -> &'static str {
        match self {
            Self::English => "en",
            Self::Spanish => "es",
        }
    }

    fn parse(value: &str) -> Option<Self> {
        match value {
            "en" => Some(Self::English),
            "es" => Some(Self::Spanish),
            _ => None,
        }
    }
}

/// Perceived brightness of the VR world, the desktop screen and the virtual
/// keyboard (brightness plan): 20–100 % in 5 % steps, 100 % by default. The
/// menu, the watch and the laser never dim, so it can always be raised again.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Brightness {
    percent: u8,
}

impl Default for Brightness {
    fn default() -> Self {
        Self { percent: 100 }
    }
}

impl Brightness {
    pub(crate) const MIN_PERCENT: f32 = 20.0;
    pub(crate) const MAX_PERCENT: f32 = 100.0;
    pub(crate) const STEP_PERCENT: f32 = 5.0;
    /// Display gamma: the compositor scales linear light, the eye sees it
    /// roughly as its 1/2.2 power.
    const GAMMA: f32 = 2.2;

    /// Rounds to the nearest 5 %; `None` outside 20–100 %.
    pub(crate) fn from_percent(percent: f32) -> Option<Self> {
        let steps = (percent / Self::STEP_PERCENT).round();
        let percent = steps * Self::STEP_PERCENT;
        (percent.is_finite() && (Self::MIN_PERCENT..=Self::MAX_PERCENT).contains(&percent))
            .then_some(Self {
                percent: percent as u8,
            })
    }

    pub(crate) fn percent(self) -> f32 {
        f32::from(self.percent)
    }

    /// Linear colour scale for the compositor, so each 5 % step looks
    /// about the same: `(percent / 100)^2.2`, exactly `1.0` at 100 %.
    pub(crate) fn color_scale(self) -> f32 {
        if self.percent >= 100 {
            1.0
        } else {
            (f32::from(self.percent) / 100.0).powf(Self::GAMMA)
        }
    }

    /// Whole percent, a multiple of 5 within 20–100.
    fn parse(value: &str) -> Option<Self> {
        let percent = value.parse::<u8>().ok()?;
        (percent % 5 == 0)
            .then(|| Self::from_percent(f32::from(percent)))
            .flatten()
    }
}

/// Time right-controller B is held to open or close the menu (D6):
/// 2.0–5.0 s in 0.1 s steps, 3.0 s by default.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct MenuHold {
    deciseconds: u8,
}

impl Default for MenuHold {
    fn default() -> Self {
        Self { deciseconds: 30 }
    }
}

impl MenuHold {
    pub(crate) const MIN_SECONDS: f32 = 2.0;
    pub(crate) const MAX_SECONDS: f32 = 5.0;

    /// Rounds to 0.1 s; `None` outside 2.0–5.0 s.
    pub(crate) fn from_seconds(seconds: f32) -> Option<Self> {
        let deciseconds = (seconds * 10.0).round();
        (deciseconds.is_finite()
            && (Self::MIN_SECONDS * 10.0..=Self::MAX_SECONDS * 10.0).contains(&deciseconds))
        .then_some(Self {
            deciseconds: deciseconds as u8,
        })
    }

    pub(crate) fn seconds(self) -> f32 {
        f32::from(self.deciseconds) / 10.0
    }

    pub(crate) fn nanos(self) -> u64 {
        u64::from(self.deciseconds) * 100_000_000
    }

    fn parse(value: &str) -> Option<Self> {
        value.parse::<f32>().ok().and_then(Self::from_seconds)
    }

    fn name(self) -> String {
        format!("{}.{}", self.deciseconds / 10, self.deciseconds % 10)
    }
}

/// Whether the remembered server is connected to at startup (UX-9).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) enum AutoConnect {
    #[default]
    On,
    Off,
}

impl AutoConnect {
    const fn name(self) -> &'static str {
        match self {
            Self::On => "on",
            Self::Off => "off",
        }
    }

    fn parse(value: &str) -> Option<Self> {
        match value {
            "on" => Some(Self::On),
            "off" => Some(Self::Off),
            _ => None,
        }
    }
}

/// Whether the Quest XR loop waits briefly (up to 2 ms) for the AHB->Vulkan
/// conversion fence so freshly decoded frames present in the same tick (`FX-5`).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) enum SameFrameAhb {
    #[default]
    On,
    Off,
}

impl SameFrameAhb {
    fn parse(value: &str) -> Option<Self> {
        match value {
            "on" => Some(Self::On),
            "off" => Some(Self::Off),
            _ => None,
        }
    }
}

/// When the controller watch shows (`watch=`, plan BUB-7).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) enum WatchMode {
    /// With the look-at-the-watch gesture, and always with the menu open.
    #[default]
    Gaze,
    Always,
    Off,
}

impl WatchMode {
    /// In the order of the menu selector.
    pub(crate) const ALL: [Self; 3] = [Self::Gaze, Self::Always, Self::Off];

    const fn name(self) -> &'static str {
        match self {
            Self::Gaze => "gaze",
            Self::Always => "always",
            Self::Off => "off",
        }
    }

    fn parse(value: &str) -> Option<Self> {
        match value {
            "gaze" => Some(Self::Gaze),
            "always" => Some(Self::Always),
            "off" => Some(Self::Off),
            _ => None,
        }
    }
}

/// Controller wearing the watch (`watch_hand=`, plan R8); the other hand's
/// laser operates it.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) enum WatchHand {
    #[default]
    Right,
    Left,
}

impl WatchHand {
    /// In the order of the menu selector.
    pub(crate) const ALL: [Self; 2] = [Self::Left, Self::Right];

    const fn name(self) -> &'static str {
        match self {
            Self::Right => "right",
            Self::Left => "left",
        }
    }

    fn parse(value: &str) -> Option<Self> {
        match value {
            "right" => Some(Self::Right),
            "left" => Some(Self::Left),
            _ => None,
        }
    }
}

/// Hour format of the watch (`clock=`, plan R7).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) enum ClockFormat {
    #[default]
    H24,
    H12,
}

impl ClockFormat {
    /// In the order of the menu selector.
    pub(crate) const ALL: [Self; 2] = [Self::H24, Self::H12];

    const fn name(self) -> &'static str {
        match self {
            Self::H24 => "24h",
            Self::H12 => "12h",
        }
    }

    fn parse(value: &str) -> Option<Self> {
        match value {
            "24h" => Some(Self::H24),
            "12h" => Some(Self::H12),
            _ => None,
        }
    }
}

/// The controller watch (BUB-7).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct WatchSettings {
    pub mode: WatchMode,
    pub hand: WatchHand,
    pub clock: ClockFormat,
}

/// The desktop screen (UX-11), in decimetres so the settings stay `Eq`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct DesktopScreen {
    pub distance_dm: u8,
    pub width_dm: u8,
    pub curved: bool,
}

impl Default for DesktopScreen {
    fn default() -> Self {
        Self::from_layout(snail_openxr_client::DesktopLayout::default())
    }
}

impl DesktopScreen {
    pub(crate) fn from_layout(layout: snail_openxr_client::DesktopLayout) -> Self {
        let layout = layout.clamped();
        let dm = |metres: f32| (metres * 10.0).round() as u8;
        Self {
            distance_dm: dm(layout.distance_m),
            width_dm: dm(layout.width_m),
            curved: layout.curved,
        }
    }

    pub(crate) fn layout(self) -> snail_openxr_client::DesktopLayout {
        snail_openxr_client::DesktopLayout {
            distance_m: f32::from(self.distance_dm) / 10.0,
            width_m: f32::from(self.width_dm) / 10.0,
            curved: self.curved,
        }
        .clamped()
    }
}

/// Metres with one decimal inside `range`, as decimetres.
fn parse_decimetres(value: &str, (low, high): (f32, f32)) -> Option<u8> {
    let metres = value.parse::<f32>().ok()?;
    (metres.is_finite() && (low..=high).contains(&metres)).then(|| (metres * 10.0).round() as u8)
}

fn format_decimetres(dm: u8) -> String {
    format!("{}.{}", dm / 10, dm % 10)
}

/// Headset display refresh rates the menu may store, in Hz.
pub(crate) const REFRESH_HZ_RANGE: std::ops::RangeInclusive<u16> = 60..=144;

fn parse_server_id(value: &str) -> Option<[u8; 16]> {
    if value.len() != 32 || !value.is_ascii() {
        return None;
    }
    let mut id = [0_u8; 16];
    for (index, byte) in id.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&value[index * 2..index * 2 + 2], 16).ok()?;
    }
    Some(id)
}

pub(crate) fn format_server_id(id: [u8; 16]) -> String {
    id.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Opt-in diagnostics.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct DebugFlags {
    /// Run the M8 codec/backend/native-image probes before OpenXR starts.
    /// They add seconds of black screen, so they are off unless asked for.
    pub probes: bool,
    /// Show the «Rocío» demo scene on a «Gota» layer (BUB-5) in front of
    /// the user, cycling the appearances, and log its GPU time.
    pub goo: bool,
}

/// Explicit server endpoints.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct ServerEndpoints {
    pub control: SocketAddr,
    pub realtime: SocketAddr,
}

impl ServerEndpoints {
    /// Default SnailXR ports on one host.
    pub(crate) const fn with_default_ports(ip: IpAddr) -> Self {
        Self {
            control: SocketAddr::new(ip, DEFAULT_CONTROL_PORT),
            realtime: SocketAddr::new(ip, DEFAULT_REALTIME_PORT),
        }
    }

    /// Both endpoints name a host and a port.
    pub(crate) fn is_usable(self) -> bool {
        [self.control, self.realtime]
            .iter()
            .all(|address| !address.ip().is_unspecified() && address.port() != 0)
    }
}

/// User-visible settings shared by every startup path.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct QuestSettings {
    /// `None` means "not configured": the app starts without networking.
    pub server: Option<ServerEndpoints>,
    pub video: VideoProfile,
    pub optics: Optics,
    pub language: Language,
    pub menu_hold: MenuHold,
    pub debug: DebugFlags,
    pub autoconnect: AutoConnect,
    /// Identity of the remembered server, to find it again after its IP
    /// changes.
    pub server_id: Option<[u8; 16]>,
    /// Headset refresh rate chosen in the menu.
    pub refresh_hz: Option<u16>,
    /// Desktop screen size and shape (UX-11).
    pub desktop: DesktopScreen,
    /// Bounded 2 ms same-frame AHB->Vulkan conversion wait (`FX-5`).
    pub same_frame_ahb: SameFrameAhb,
    /// The controller watch (BUB-7).
    pub watch: WatchSettings,
    /// Look of the menu and the watch (BUB-8); local, never sent to the PC.
    pub appearance: Appearance,
    /// The menu's drops stop floating and bouncing (HUD-8).
    pub reduce_motion: bool,
    /// Brightness of the VR world, desktop screen and keyboard.
    pub brightness: Brightness,
    /// Hold Menu and move the left controller to drag the VR world (MB-2).
    /// Local to the headset: off means it never sends the drag bits.
    pub space_drag: bool,
}

impl QuestSettings {
    /// The server to connect to at startup.
    pub(crate) fn startup_target(&self) -> Option<ServerEndpoints> {
        self.server.filter(|_| self.autoconnect == AutoConnect::On)
    }

    /// Worker configuration of the video profile; the server comes from a
    /// target the menu can change.
    pub(crate) fn worker_profile(&self) -> Result<NetworkWorkerConfig, NetworkWorkerError> {
        network::product_profile(self.video.legacy_name(), self.optics == Optics::Headset)
    }

    /// Network worker configuration, or `None` while no server is configured.
    pub(crate) fn worker_config(&self) -> Result<Option<NetworkWorkerConfig>, NetworkWorkerError> {
        let Some(server) = self.server else {
            return Ok(None);
        };
        network::endpoint_profile(
            server.control,
            server.realtime,
            self.video.legacy_name(),
            self.optics == Optics::Headset,
        )
        .map(Some)
    }
}

/// Which file provided the settings.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum SettingsSource {
    /// No file: defaults, networking disabled.
    Defaults,
    /// `snailxr_m6_endpoints.conf` (lab runbooks).
    LegacyEndpoints(PathBuf),
    /// `snailxr_settings.conf`.
    Settings(PathBuf),
}

/// Parsed settings plus what was skipped for forward compatibility.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct ParsedSettings {
    pub settings: QuestSettings,
    /// `version=` found in the file (may be newer than this build).
    pub file_version: u32,
    /// First few unknown keys, for the startup log.
    pub ignored_keys: Vec<String>,
    pub ignored_key_count: usize,
    /// Unknown `debug=` flags, also ignored.
    pub ignored_debug_flags: usize,
}

/// Settings chosen at startup.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct LoadedSettings {
    pub source: SettingsSource,
    pub parsed: ParsedSettings,
}

/// Why a settings file was rejected. The app then starts without networking.
#[derive(Debug)]
pub(crate) enum SettingsError {
    Io(io::Error),
    TooLarge {
        limit: u64,
    },
    MissingVersion,
    InvalidVersion,
    /// Line without `=`.
    MalformedLine {
        line: usize,
    },
    DuplicateKey {
        key: &'static str,
    },
    InvalidValue {
        key: &'static str,
        line: usize,
    },
    /// `server=` together with `control=`/`realtime=`, or only one of the two.
    AmbiguousEndpoints,
    Legacy(NetworkWorkerError),
    Network(NetworkWorkerError),
}

impl fmt::Display for SettingsError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(formatter, "cannot read settings: {error}"),
            Self::TooLarge { limit } => write!(formatter, "settings file exceeds {limit} bytes"),
            Self::MissingVersion => formatter.write_str("settings file has no version= line"),
            Self::InvalidVersion => {
                formatter.write_str("settings version must be a positive integer")
            }
            Self::MalformedLine { line } => write!(formatter, "line {line} is not key=value"),
            Self::DuplicateKey { key } => write!(formatter, "{key}= appears more than once"),
            Self::InvalidValue { key, line } => {
                write!(formatter, "invalid value for {key}= on line {line}")
            }
            Self::AmbiguousEndpoints => formatter.write_str(
                "use either server=IP[:port] or both control=IP:port and realtime=IP:port",
            ),
            Self::Legacy(error) => write!(formatter, "{LEGACY_ENDPOINTS_FILE_NAME}: {error}"),
            Self::Network(error) => write!(formatter, "invalid server settings: {error}"),
        }
    }
}

impl std::error::Error for SettingsError {}

impl From<io::Error> for SettingsError {
    fn from(value: io::Error) -> Self {
        Self::Io(value)
    }
}

/// Parses `snailxr_settings.conf`.
pub(crate) fn parse_settings(input: &str) -> Result<ParsedSettings, SettingsError> {
    if input.len() as u64 > MAX_SETTINGS_BYTES {
        return Err(SettingsError::TooLarge {
            limit: MAX_SETTINGS_BYTES,
        });
    }
    let mut parsed = ParsedSettings::default();
    let mut version = None;
    let mut server: Option<SocketAddr> = None;
    let mut control: Option<SocketAddr> = None;
    let mut realtime: Option<SocketAddr> = None;
    let mut video = None;
    let mut optics = None;
    let mut language = None;
    let mut menu_hold = None;
    let mut debug = None;
    let mut autoconnect = None;
    let mut server_id = None;
    let mut refresh_hz = None;
    let mut desktop_distance = None;
    let mut desktop_width = None;
    let mut desktop_curved = None;
    let mut same_frame_ahb = None;
    let mut watch_mode = None;
    let mut watch_hand = None;
    let mut clock = None;
    let mut appearance = None;
    let mut reduce_motion = None;
    let mut brightness = None;
    let mut space_drag = None;
    for (index, raw) in input.lines().enumerate() {
        let line_number = index + 1;
        let line = strip_comment(raw).trim();
        if line.is_empty() {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            return Err(SettingsError::MalformedLine { line: line_number });
        };
        let (key, value) = (key.trim(), value.trim());
        let invalid = |key| SettingsError::InvalidValue {
            key,
            line: line_number,
        };
        match key {
            "version" => {
                let parsed_version = value
                    .parse::<u32>()
                    .ok()
                    .filter(|version| *version != 0)
                    .ok_or(SettingsError::InvalidVersion)?;
                set_once(&mut version, "version", parsed_version)?;
            }
            "server" => {
                let address = parse_server(value).ok_or_else(|| invalid("server"))?;
                set_once(&mut server, "server", address)?;
            }
            "control" => {
                let address = value.parse().map_err(|_| invalid("control"))?;
                set_once(&mut control, "control", address)?;
            }
            "realtime" => {
                let address = value.parse().map_err(|_| invalid("realtime"))?;
                set_once(&mut realtime, "realtime", address)?;
            }
            "video" => {
                let profile = VideoProfile::parse(value).ok_or_else(|| invalid("video"))?;
                set_once(&mut video, "video", profile)?;
            }
            "optics" => {
                let value = Optics::parse(value).ok_or_else(|| invalid("optics"))?;
                set_once(&mut optics, "optics", value)?;
            }
            "language" => {
                let value = Language::parse(value).ok_or_else(|| invalid("language"))?;
                set_once(&mut language, "language", value)?;
            }
            "menu_hold" => {
                let value = MenuHold::parse(value).ok_or_else(|| invalid("menu_hold"))?;
                set_once(&mut menu_hold, "menu_hold", value)?;
            }
            "autoconnect" => {
                let value = AutoConnect::parse(value).ok_or_else(|| invalid("autoconnect"))?;
                set_once(&mut autoconnect, "autoconnect", value)?;
            }
            "server_id" => {
                let value = parse_server_id(value).ok_or_else(|| invalid("server_id"))?;
                set_once(&mut server_id, "server_id", value)?;
            }
            "refresh" => {
                let value = value
                    .parse::<u16>()
                    .ok()
                    .filter(|hz| REFRESH_HZ_RANGE.contains(hz))
                    .ok_or_else(|| invalid("refresh"))?;
                set_once(&mut refresh_hz, "refresh", value)?;
            }
            "desktop_distance" => {
                let value = parse_decimetres(value, snail_openxr_client::DESKTOP_DISTANCE_RANGE)
                    .ok_or_else(|| invalid("desktop_distance"))?;
                set_once(&mut desktop_distance, "desktop_distance", value)?;
            }
            "desktop_width" => {
                let value = parse_decimetres(value, snail_openxr_client::DESKTOP_WIDTH_RANGE)
                    .ok_or_else(|| invalid("desktop_width"))?;
                set_once(&mut desktop_width, "desktop_width", value)?;
            }
            "desktop_shape" => {
                let value = match value {
                    "curved" => true,
                    "flat" => false,
                    _ => return Err(invalid("desktop_shape")),
                };
                set_once(&mut desktop_curved, "desktop_shape", value)?;
            }
            "same_frame_ahb" => {
                let value = SameFrameAhb::parse(value).ok_or_else(|| invalid("same_frame_ahb"))?;
                set_once(&mut same_frame_ahb, "same_frame_ahb", value)?;
            }
            "watch" => {
                let value = WatchMode::parse(value).ok_or_else(|| invalid("watch"))?;
                set_once(&mut watch_mode, "watch", value)?;
            }
            "watch_hand" => {
                let value = WatchHand::parse(value).ok_or_else(|| invalid("watch_hand"))?;
                set_once(&mut watch_hand, "watch_hand", value)?;
            }
            "clock" => {
                let value = ClockFormat::parse(value).ok_or_else(|| invalid("clock"))?;
                set_once(&mut clock, "clock", value)?;
            }
            "appearance" => {
                let value = Appearance::from_key(value).ok_or_else(|| invalid("appearance"))?;
                set_once(&mut appearance, "appearance", value)?;
            }
            "reduce_motion" => {
                let value = match value {
                    "on" => true,
                    "off" => false,
                    _ => return Err(invalid("reduce_motion")),
                };
                set_once(&mut reduce_motion, "reduce_motion", value)?;
            }
            "brightness" => {
                let value = Brightness::parse(value).ok_or_else(|| invalid("brightness"))?;
                set_once(&mut brightness, "brightness", value)?;
            }
            "space_drag" => {
                let value = match value {
                    "on" => true,
                    "off" => false,
                    _ => return Err(invalid("space_drag")),
                };
                set_once(&mut space_drag, "space_drag", value)?;
            }
            "debug" => {
                let (flags, unknown) = parse_debug_flags(value);
                set_once(&mut debug, "debug", flags)?;
                parsed.ignored_debug_flags += unknown;
            }
            unknown => {
                parsed.ignored_key_count += 1;
                if parsed.ignored_keys.len() < MAX_REPORTED_IGNORED_KEYS {
                    parsed.ignored_keys.push(unknown.chars().take(32).collect());
                }
            }
        }
    }
    parsed.file_version = version.ok_or(SettingsError::MissingVersion)?;
    let endpoints = match (server, control, realtime) {
        (None, None, None) => None,
        (Some(control), None, None) => Some(ServerEndpoints {
            control,
            realtime: SocketAddr::new(control.ip(), DEFAULT_REALTIME_PORT),
        }),
        (None, Some(control), Some(realtime)) => Some(ServerEndpoints { control, realtime }),
        _ => return Err(SettingsError::AmbiguousEndpoints),
    };
    parsed.settings = QuestSettings {
        server: endpoints,
        video: video.unwrap_or_default(),
        optics: optics.unwrap_or_default(),
        language: language.unwrap_or_default(),
        menu_hold: menu_hold.unwrap_or_default(),
        debug: debug.unwrap_or_default(),
        autoconnect: autoconnect.unwrap_or_default(),
        server_id,
        refresh_hz,
        desktop: {
            let defaults = DesktopScreen::default();
            DesktopScreen {
                distance_dm: desktop_distance.unwrap_or(defaults.distance_dm),
                width_dm: desktop_width.unwrap_or(defaults.width_dm),
                curved: desktop_curved.unwrap_or(defaults.curved),
            }
        },
        same_frame_ahb: same_frame_ahb.unwrap_or_default(),
        watch: WatchSettings {
            mode: watch_mode.unwrap_or_default(),
            hand: watch_hand.unwrap_or_default(),
            clock: clock.unwrap_or_default(),
        },
        appearance: appearance.unwrap_or_default(),
        reduce_motion: reduce_motion.unwrap_or(false),
        brightness: brightness.unwrap_or_default(),
        space_drag: space_drag.unwrap_or(false),
    };
    // Reject unusable endpoints now rather than at worker start.
    parsed
        .settings
        .worker_config()
        .map_err(SettingsError::Network)?;
    Ok(parsed)
}

/// Parses the legacy endpoints file: the original strict format plus `debug=`.
pub(crate) fn parse_legacy_endpoints(input: &str) -> Result<ParsedSettings, SettingsError> {
    let mut debug = DebugFlags::default();
    let mut ignored_debug_flags = 0;
    let mut endpoints = String::with_capacity(input.len());
    for line in input.lines() {
        if let Some(value) = line.trim().strip_prefix("debug=") {
            let (flags, unknown) = parse_debug_flags(value);
            debug.probes |= flags.probes;
            debug.goo |= flags.goo;
            ignored_debug_flags += unknown;
        } else {
            endpoints.push_str(line);
            endpoints.push('\n');
        }
    }
    let config = network::parse_debug_endpoints(&endpoints).map_err(SettingsError::Legacy)?;
    let video = if config.pcvr_avc_sbs {
        VideoProfile::PcvrAvcSbs
    } else if config.avc_native_sink {
        VideoProfile::AvcNativeSink
    } else if config.avc_fixture_sink {
        VideoProfile::AvcFixtureSink
    } else {
        VideoProfile::Synthetic
    };
    Ok(ParsedSettings {
        settings: QuestSettings {
            server: Some(ServerEndpoints {
                control: config.control_address,
                realtime: config.realtime_address,
            }),
            video,
            optics: if config.headset_optics {
                Optics::Headset
            } else {
                Optics::Nominal
            },
            language: Language::default(),
            menu_hold: MenuHold::default(),
            debug,
            autoconnect: AutoConnect::On,
            server_id: None,
            refresh_hz: None,
            desktop: DesktopScreen::default(),
            same_frame_ahb: SameFrameAhb::default(),
            watch: WatchSettings::default(),
            appearance: Appearance::default(),
            reduce_motion: false,
            brightness: Brightness::default(),
            space_drag: false,
        },
        file_version: 0,
        ignored_keys: Vec::new(),
        ignored_key_count: 0,
        ignored_debug_flags,
    })
}

/// Writes the canonical form of `settings` (round-trips through [`parse_settings`]).
pub(crate) fn serialize_settings(settings: &QuestSettings) -> String {
    let mut output = format!("version={SETTINGS_FORMAT_VERSION}\n");
    if let Some(server) = settings.server {
        let default_pair = ServerEndpoints::with_default_ports(server.control.ip());
        if server == default_pair {
            output.push_str(&format!("server={}\n", format_ip(server.control.ip())));
        } else {
            output.push_str(&format!(
                "control={}\nrealtime={}\n",
                server.control, server.realtime
            ));
        }
    }
    output.push_str(&format!(
        "video={}\noptics={}\nlanguage={}\nmenu_hold={}\n",
        settings.video.name(),
        settings.optics.name(),
        settings.language.code(),
        settings.menu_hold.name()
    ));
    output.push_str(&format!("autoconnect={}\n", settings.autoconnect.name()));
    if let Some(id) = settings.server_id {
        output.push_str(&format!("server_id={}\n", format_server_id(id)));
    }
    if let Some(hz) = settings.refresh_hz {
        output.push_str(&format!("refresh={hz}\n"));
    }
    if settings.desktop != DesktopScreen::default() {
        output.push_str(&format!(
            "desktop_distance={}\ndesktop_width={}\ndesktop_shape={}\n",
            format_decimetres(settings.desktop.distance_dm),
            format_decimetres(settings.desktop.width_dm),
            if settings.desktop.curved {
                "curved"
            } else {
                "flat"
            }
        ));
    }
    if settings.same_frame_ahb == SameFrameAhb::Off {
        output.push_str("same_frame_ahb=off\n");
    }
    let watch = settings.watch;
    let defaults = WatchSettings::default();
    if watch.mode != defaults.mode {
        output.push_str(&format!("watch={}\n", watch.mode.name()));
    }
    if watch.hand != defaults.hand {
        output.push_str(&format!("watch_hand={}\n", watch.hand.name()));
    }
    if watch.clock != defaults.clock {
        output.push_str(&format!("clock={}\n", watch.clock.name()));
    }
    if settings.appearance != Appearance::default() {
        output.push_str(&format!("appearance={}\n", settings.appearance.key()));
    }
    if settings.reduce_motion {
        output.push_str("reduce_motion=on\n");
    }
    if settings.brightness != Brightness::default() {
        output.push_str(&format!("brightness={}\n", settings.brightness.percent));
    }
    if settings.space_drag {
        output.push_str("space_drag=on\n");
    }
    let debug: Vec<&str> = [
        ("probes", settings.debug.probes),
        ("goo", settings.debug.goo),
    ]
    .into_iter()
    .filter_map(|(name, on)| on.then_some(name))
    .collect();
    if !debug.is_empty() {
        output.push_str(&format!("debug={}\n", debug.join(",")));
    }
    output
}

/// Loads the startup settings from the app's internal files directory.
///
/// Priority: legacy endpoints file, then `snailxr_settings.conf`, then defaults.
/// With the legacy file, menu preferences still come from the settings file
/// when it is readable.
pub(crate) fn load_settings(directory: &Path) -> Result<LoadedSettings, SettingsError> {
    let legacy = directory.join(LEGACY_ENDPOINTS_FILE_NAME);
    let path = directory.join(SETTINGS_FILE_NAME);
    if let Some(input) = read_bounded(&legacy, network::MAX_DEBUG_CONFIG_BYTES)? {
        let mut parsed = parse_legacy_endpoints(&input)?;
        let preferences = read_bounded(&path, MAX_SETTINGS_BYTES)
            .ok()
            .flatten()
            .and_then(|input| parse_settings(&input).ok());
        if let Some(preferences) = preferences {
            parsed.settings.language = preferences.settings.language;
            parsed.settings.menu_hold = preferences.settings.menu_hold;
            parsed.settings.refresh_hz = preferences.settings.refresh_hz;
            parsed.settings.desktop = preferences.settings.desktop;
            parsed.settings.same_frame_ahb = preferences.settings.same_frame_ahb;
            parsed.settings.watch = preferences.settings.watch;
            parsed.settings.appearance = preferences.settings.appearance;
            parsed.settings.reduce_motion = preferences.settings.reduce_motion;
            parsed.settings.brightness = preferences.settings.brightness;
            parsed.settings.space_drag = preferences.settings.space_drag;
        }
        return Ok(LoadedSettings {
            parsed,
            source: SettingsSource::LegacyEndpoints(legacy),
        });
    }
    if let Some(input) = read_bounded(&path, MAX_SETTINGS_BYTES)? {
        return Ok(LoadedSettings {
            parsed: parse_settings(&input)?,
            source: SettingsSource::Settings(path),
        });
    }
    Ok(LoadedSettings {
        source: SettingsSource::Defaults,
        parsed: ParsedSettings {
            file_version: SETTINGS_FORMAT_VERSION,
            ..ParsedSettings::default()
        },
    })
}

/// Atomically replaces `snailxr_settings.conf` (write, fsync, rename).
pub(crate) fn save_settings(directory: &Path, settings: &QuestSettings) -> io::Result<PathBuf> {
    let path = directory.join(SETTINGS_FILE_NAME);
    let temporary = directory.join(format!("{SETTINGS_FILE_NAME}.tmp"));
    {
        let mut file = std::fs::File::create(&temporary)?;
        file.write_all(serialize_settings(settings).as_bytes())?;
        file.sync_all()?;
    }
    std::fs::rename(&temporary, &path)?;
    Ok(path)
}

fn read_bounded(path: &Path, limit: u64) -> Result<Option<String>, SettingsError> {
    let file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    if file.metadata()?.len() > limit {
        return Err(SettingsError::TooLarge { limit });
    }
    let mut input = String::new();
    file.take(limit + 1).read_to_string(&mut input)?;
    if input.len() as u64 > limit {
        return Err(SettingsError::TooLarge { limit });
    }
    Ok(Some(input))
}

fn strip_comment(line: &str) -> &str {
    line.split_once('#').map_or(line, |(before, _)| before)
}

fn set_once<T>(slot: &mut Option<T>, key: &'static str, value: T) -> Result<(), SettingsError> {
    if slot.replace(value).is_some() {
        return Err(SettingsError::DuplicateKey { key });
    }
    Ok(())
}

/// `IP`, `IP:port`, `[v6]` or `[v6]:port`; the port is the control port.
fn parse_server(value: &str) -> Option<SocketAddr> {
    if let Ok(address) = value.parse::<SocketAddr>() {
        return Some(address);
    }
    let ip = value
        .strip_prefix('[')
        .and_then(|rest| rest.strip_suffix(']'))
        .unwrap_or(value);
    ip.parse::<IpAddr>()
        .ok()
        .map(|ip| SocketAddr::new(ip, DEFAULT_CONTROL_PORT))
}

fn format_ip(ip: IpAddr) -> String {
    match ip {
        IpAddr::V4(ip) => ip.to_string(),
        IpAddr::V6(ip) => format!("[{ip}]"),
    }
}

/// Known flags and the number of unknown ones (ignored).
fn parse_debug_flags(value: &str) -> (DebugFlags, usize) {
    let mut flags = DebugFlags::default();
    let mut unknown = 0;
    for flag in value
        .split(',')
        .map(str::trim)
        .filter(|flag| !flag.is_empty())
    {
        match flag {
            "probes" => flags.probes = true,
            "goo" => flags.goo = true,
            _ => unknown += 1,
        }
    }
    (flags, unknown)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let directory =
            std::env::temp_dir().join(format!("snailxr-settings-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir_all(&directory).unwrap();
        directory
    }

    #[test]
    fn minimal_file_uses_product_defaults() {
        let parsed = parse_settings("version=1\nserver=192.168.1.20\n").unwrap();
        let server = parsed.settings.server.unwrap();
        assert_eq!(server.control, "192.168.1.20:39451".parse().unwrap());
        assert_eq!(server.realtime, "192.168.1.20:39452".parse().unwrap());
        assert_eq!(parsed.settings.video, VideoProfile::PcvrAvcSbs);
        assert_eq!(parsed.settings.optics, Optics::Headset);
        assert_eq!(parsed.settings.language, Language::English);
        assert_eq!(parsed.settings.menu_hold.seconds(), 3.0);
        assert!(!parsed.settings.debug.probes);
        let config = parsed.settings.worker_config().unwrap().unwrap();
        assert!(config.pcvr_avc_sbs && config.avc_native_sink && config.headset_optics);
    }

    #[test]
    fn server_port_and_explicit_endpoints_are_supported() {
        let with_port = parse_settings("version=1\nserver=10.0.0.2:4000").unwrap();
        let server = with_port.settings.server.unwrap();
        assert_eq!(server.control, "10.0.0.2:4000".parse().unwrap());
        assert_eq!(server.realtime, "10.0.0.2:39452".parse().unwrap());

        let explicit = parse_settings(
            "version=1\ncontrol=10.0.0.2:4000\nrealtime=10.0.0.2:4001\nvideo=synthetic\noptics=nominal\nlanguage=es\ndebug=probes",
        )
        .unwrap();
        let settings = explicit.settings;
        assert_eq!(
            settings.server.unwrap().realtime,
            "10.0.0.2:4001".parse().unwrap()
        );
        assert_eq!(settings.video, VideoProfile::Synthetic);
        assert_eq!(settings.optics, Optics::Nominal);
        assert_eq!(settings.language, Language::Spanish);
        assert!(settings.debug.probes);
        let config = settings.worker_config().unwrap().unwrap();
        assert!(!config.avc_fixture_sink && !config.headset_optics);
    }

    #[test]
    fn unknown_keys_and_newer_versions_are_ignored_not_fatal() {
        let parsed = parse_settings(
            "# written by a future app\nversion=3\nserver=10.0.0.2\nmenu_hold_ms=3000\ndesktop_curvature=0.4 # later\ndebug=probes,trace\n",
        )
        .unwrap();
        assert_eq!(parsed.file_version, 3);
        assert_eq!(parsed.ignored_key_count, 2);
        assert_eq!(parsed.ignored_keys, ["menu_hold_ms", "desktop_curvature"]);
        assert_eq!(parsed.ignored_debug_flags, 1);
        assert!(parsed.settings.debug.probes);
        assert!(!parsed.settings.debug.goo);
        let goo = parse_settings("version=1\ndebug=goo\n")
            .unwrap()
            .settings
            .debug;
        assert!(goo.goo && !goo.probes);
    }

    #[test]
    fn brightness_rounds_to_steps_and_maps_to_a_perceived_scale() {
        assert_eq!(Brightness::from_percent(57.4).unwrap().percent(), 55.0);
        assert_eq!(Brightness::from_percent(17.6).unwrap().percent(), 20.0);
        assert_eq!(Brightness::from_percent(17.4), None);
        assert_eq!(Brightness::from_percent(103.0), None);
        assert_eq!(Brightness::from_percent(f32::NAN), None);
        assert_eq!(Brightness::default().color_scale(), 1.0);
        let scale = |percent| Brightness::from_percent(percent).unwrap().color_scale();
        assert!((scale(50.0) - 0.2176).abs() < 1e-3, "{}", scale(50.0));
        assert!((scale(20.0) - 0.0290).abs() < 1e-3, "{}", scale(20.0));
        let mut last = 0.0;
        for step in 4..=20 {
            let next = scale(step as f32 * 5.0);
            assert!(next > last, "{step}");
            last = next;
        }
    }

    #[test]
    fn invalid_files_are_rejected_with_a_reason() {
        let cases = [
            ("server=10.0.0.2", "no version= line"),
            ("version=0\nserver=10.0.0.2", "positive integer"),
            ("version=1\nversion=1", "appears more than once"),
            ("version=1\nserver", "not key=value"),
            ("version=1\nvideo=hevc", "video="),
            ("version=1\nlanguage=fr", "language="),
            ("version=1\nmenu_hold=1.5", "menu_hold="),
            ("version=1\nmenu_hold=6", "menu_hold="),
            ("version=1\nmenu_hold=NaN", "menu_hold="),
            (
                "version=1\nserver=10.0.0.2\ncontrol=10.0.0.2:1",
                "either server=",
            ),
            ("version=1\ncontrol=10.0.0.2:1", "either server="),
            ("version=1\nserver=0.0.0.0", "invalid server settings"),
        ];
        for (input, expected) in cases {
            let error = parse_settings(input).unwrap_err().to_string();
            assert!(error.contains(expected), "{input:?} -> {error}");
        }
        assert!(matches!(
            parse_settings(&"#".repeat(4_097)),
            Err(SettingsError::TooLarge { .. })
        ));
    }

    #[test]
    fn no_server_means_networking_disabled() {
        let parsed = parse_settings("version=1\nlanguage=es\n").unwrap();
        assert_eq!(parsed.settings.server, None);
        assert!(parsed.settings.worker_config().unwrap().is_none());
    }

    #[test]
    fn space_drag_is_off_by_default_and_only_written_when_on() {
        let defaults = QuestSettings::default();
        assert!(!defaults.space_drag);
        assert!(!serialize_settings(&defaults).contains("space_drag"));
        for (line, expected) in [("space_drag=on", true), ("space_drag=off", false)] {
            let parsed = parse_settings(&format!("version=1\n{line}\n")).unwrap();
            assert_eq!(parsed.settings.space_drag, expected, "{line}");
        }
        let on = QuestSettings {
            space_drag: true,
            ..QuestSettings::default()
        };
        assert!(serialize_settings(&on).contains("space_drag=on\n"));
    }

    #[test]
    fn serialization_round_trips() {
        let samples = [
            QuestSettings::default(),
            QuestSettings {
                server: Some(ServerEndpoints::with_default_ports(
                    "192.168.1.20".parse().unwrap(),
                )),
                ..QuestSettings::default()
            },
            QuestSettings {
                server: Some(ServerEndpoints {
                    control: "[fe80::1]:4000".parse().unwrap(),
                    realtime: "[fe80::1]:4001".parse().unwrap(),
                }),
                video: VideoProfile::AvcFixtureSink,
                optics: Optics::Nominal,
                language: Language::Spanish,
                menu_hold: MenuHold::from_seconds(4.5).unwrap(),
                debug: DebugFlags {
                    probes: true,
                    goo: true,
                },
                autoconnect: AutoConnect::Off,
                server_id: Some([0xA5; 16]),
                refresh_hz: Some(90),
                desktop: DesktopScreen {
                    distance_dm: 22,
                    width_dm: 35,
                    curved: false,
                },
                same_frame_ahb: SameFrameAhb::Off,
                watch: WatchSettings {
                    mode: WatchMode::Always,
                    hand: WatchHand::Left,
                    clock: ClockFormat::H12,
                },
                appearance: Appearance::CreamBubbles,
                reduce_motion: true,
                brightness: Brightness::from_percent(35.0).unwrap(),
                space_drag: true,
            },
            QuestSettings {
                watch: WatchSettings {
                    mode: WatchMode::Off,
                    ..WatchSettings::default()
                },
                ..QuestSettings::default()
            },
            QuestSettings {
                server: Some(ServerEndpoints::with_default_ports(
                    "fe80::2".parse().unwrap(),
                )),
                ..QuestSettings::default()
            },
        ];
        for settings in samples {
            let text = serialize_settings(&settings);
            let parsed = parse_settings(&text).unwrap();
            assert_eq!(parsed.settings, settings, "{text}");
            assert_eq!(parsed.file_version, SETTINGS_FORMAT_VERSION);
            assert_eq!(parsed.ignored_key_count, 0);
        }
    }

    #[test]
    fn connect_preferences_parse_and_reject_bad_values() {
        let parsed = parse_settings(
            "version=1\nserver=10.0.0.5\nautoconnect=off\nserver_id=00112233445566778899aabbccddeeff\nrefresh=120\n",
        )
        .unwrap()
        .settings;
        assert_eq!(parsed.autoconnect, AutoConnect::Off);
        assert_eq!(parsed.startup_target(), None, "remembered, not connected");
        assert_eq!(
            parsed.server_id.map(format_server_id).as_deref(),
            Some("00112233445566778899aabbccddeeff")
        );
        assert_eq!(parsed.refresh_hz, Some(120));
        assert_eq!(parsed.desktop, DesktopScreen::default());
        let screen = parse_settings(
            "version=1\ndesktop_distance=2.25\ndesktop_width=4\ndesktop_shape=flat\n",
        )
        .unwrap()
        .settings
        .desktop;
        // Decimetres: 2.25 m rounds to 2.3 m.
        assert_eq!(
            (screen.distance_dm, screen.width_dm, screen.curved),
            (23, 40, false)
        );
        let layout = screen.layout();
        assert!((layout.distance_m - 2.3).abs() < 1e-6 && !layout.curved);
        let defaults = parse_settings("version=1\nserver=10.0.0.5\n")
            .unwrap()
            .settings;
        assert_eq!(defaults.autoconnect, AutoConnect::On);
        assert_eq!(defaults.same_frame_ahb, SameFrameAhb::On);
        assert!(defaults.startup_target().is_some());
        let disabled_same_frame = parse_settings("version=1\nsame_frame_ahb=off\n")
            .unwrap()
            .settings;
        assert_eq!(disabled_same_frame.same_frame_ahb, SameFrameAhb::Off);
        let enabled_same_frame = parse_settings("version=1\nsame_frame_ahb=on\n")
            .unwrap()
            .settings;
        assert_eq!(enabled_same_frame.same_frame_ahb, SameFrameAhb::On);
        // The watch (BUB-7): right hand, look gesture and 24 h by default.
        assert_eq!(defaults.watch, WatchSettings::default());
        assert_eq!(
            (
                defaults.watch.mode,
                defaults.watch.hand,
                defaults.watch.clock
            ),
            (WatchMode::Gaze, WatchHand::Right, ClockFormat::H24)
        );
        let watch = parse_settings("version=1\nwatch=always\nwatch_hand=left\nclock=12h\n")
            .unwrap()
            .settings
            .watch;
        assert_eq!(
            (watch.mode, watch.hand, watch.clock),
            (WatchMode::Always, WatchHand::Left, ClockFormat::H12)
        );
        assert!(!serialize_settings(&defaults).contains("watch"));
        assert_eq!(defaults.appearance, Appearance::Nacar);
        assert!(!serialize_settings(&defaults).contains("appearance"));
        for appearance in Appearance::ALL {
            let parsed = parse_settings(&format!("version=1\nappearance={}\n", appearance.key()))
                .unwrap()
                .settings;
            assert_eq!(parsed.appearance, appearance);
        }
        // Reduce motion (HUD-8): off by default and only written when on.
        assert!(!defaults.reduce_motion);
        assert!(!serialize_settings(&defaults).contains("reduce_motion"));
        for (line, expected) in [("reduce_motion=on", true), ("reduce_motion=off", false)] {
            let parsed = parse_settings(&format!("version=1\n{line}\n"))
                .unwrap()
                .settings;
            assert_eq!(parsed.reduce_motion, expected, "{line}");
        }
        // Brightness: 100 % by default and only written when lower.
        assert_eq!(defaults.brightness.percent(), 100.0);
        assert!(!serialize_settings(&defaults).contains("brightness"));
        for percent in [20_u8, 55, 100] {
            let parsed = parse_settings(&format!("version=1\nbrightness={percent}\n"))
                .unwrap()
                .settings;
            assert_eq!(parsed.brightness.percent(), f32::from(percent));
        }
        for bad in [
            "autoconnect=maybe",
            "same_frame_ahb=maybe",
            "server_id=0011",
            "server_id=zz112233445566778899aabbccddeeff",
            "refresh=30",
            "refresh=ninety",
            "desktop_distance=0.5",
            "desktop_width=9",
            "desktop_shape=round",
            "watch=sometimes",
            "watch_hand=both",
            "clock=24",
            "appearance=neon",
            "reduce_motion=yes",
            "brightness=0",
            "brightness=15",
            "brightness=105",
            "brightness=85.5",
            "brightness=83",
            "brightness=-50",
            "brightness=abc",
            "space_drag=maybe",
        ] {
            assert!(
                matches!(
                    parse_settings(&format!("version=1\n{bad}\n")),
                    Err(SettingsError::InvalidValue { .. })
                ),
                "{bad}"
            );
        }
        assert!(defaults.worker_profile().unwrap().pcvr_avc_sbs);
    }

    #[test]
    fn menu_hold_accepts_two_to_five_seconds_in_tenths() {
        for (text, seconds) in [("2", 2.0), ("3.0", 3.0), ("4.46", 4.5), ("5", 5.0)] {
            let parsed = parse_settings(&format!("version=1\nmenu_hold={text}")).unwrap();
            assert_eq!(parsed.settings.menu_hold.seconds(), seconds, "{text}");
        }
        assert_eq!(MenuHold::default().nanos(), 3_000_000_000);
        assert_eq!(MenuHold::from_seconds(2.5).unwrap().name(), "2.5");
        assert!(MenuHold::from_seconds(1.94).is_none());
        assert!(MenuHold::from_seconds(f32::INFINITY).is_none());
    }

    #[test]
    fn legacy_file_keeps_its_strict_format_and_learns_debug() {
        let parsed = parse_legacy_endpoints(
            "control=127.0.0.1:3000\nrealtime=127.0.0.1:3001\nvideo=pcvr-avc-sbs\noptics=headset\ndebug=probes\n",
        )
        .unwrap();
        assert_eq!(parsed.settings.video, VideoProfile::PcvrAvcSbs);
        assert_eq!(parsed.settings.optics, Optics::Headset);
        assert!(parsed.settings.debug.probes);
        let plain =
            parse_legacy_endpoints("control=127.0.0.1:3000\nrealtime=127.0.0.1:3001").unwrap();
        // Legacy defaults are unchanged: synthetic video, nominal optics, no probes.
        assert_eq!(plain.settings.video, VideoProfile::Synthetic);
        assert_eq!(plain.settings.optics, Optics::Nominal);
        assert!(!plain.settings.debug.probes);
        assert!(parse_legacy_endpoints(
            "control=127.0.0.1:3000\nrealtime=127.0.0.1:3001\nlanguage=es"
        )
        .is_err());
    }

    #[test]
    fn legacy_file_has_priority_and_missing_files_mean_defaults() {
        let directory = temp_dir("priority");
        let loaded = load_settings(&directory).unwrap();
        assert_eq!(loaded.source, SettingsSource::Defaults);
        assert_eq!(loaded.parsed.settings.server, None);

        let saved = save_settings(
            &directory,
            &QuestSettings {
                server: Some(ServerEndpoints::with_default_ports(
                    "10.0.0.9".parse().unwrap(),
                )),
                ..QuestSettings::default()
            },
        )
        .unwrap();
        assert!(!directory.join("snailxr_settings.conf.tmp").exists());
        let loaded = load_settings(&directory).unwrap();
        assert_eq!(loaded.source, SettingsSource::Settings(saved));
        assert_eq!(
            loaded.parsed.settings.server.unwrap().control,
            "10.0.0.9:39451".parse().unwrap()
        );

        std::fs::write(
            directory.join(LEGACY_ENDPOINTS_FILE_NAME),
            "control=127.0.0.1:3000\nrealtime=127.0.0.1:3001\n",
        )
        .unwrap();
        let loaded = load_settings(&directory).unwrap();
        assert!(matches!(loaded.source, SettingsSource::LegacyEndpoints(_)));
        assert_eq!(
            loaded.parsed.settings.server.unwrap().control,
            "127.0.0.1:3000".parse().unwrap()
        );
        assert_eq!(loaded.parsed.settings.language, Language::English);

        // Menu preferences saved next to the legacy file still apply.
        save_settings(
            &directory,
            &QuestSettings {
                language: Language::Spanish,
                menu_hold: MenuHold::from_seconds(2.0).unwrap(),
                appearance: Appearance::PinkBubblegum,
                reduce_motion: true,
                brightness: Brightness::from_percent(40.0).unwrap(),
                space_drag: true,
                ..QuestSettings::default()
            },
        )
        .unwrap();
        let loaded = load_settings(&directory).unwrap();
        assert!(matches!(loaded.source, SettingsSource::LegacyEndpoints(_)));
        assert!(loaded.parsed.settings.reduce_motion);
        assert_eq!(loaded.parsed.settings.brightness.percent(), 40.0);
        assert!(loaded.parsed.settings.space_drag);
        assert_eq!(
            loaded.parsed.settings.server.unwrap().control,
            "127.0.0.1:3000".parse().unwrap()
        );
        assert_eq!(loaded.parsed.settings.language, Language::Spanish);
        assert_eq!(loaded.parsed.settings.menu_hold.seconds(), 2.0);
        assert_eq!(loaded.parsed.settings.appearance, Appearance::PinkBubblegum);

        // An unreadable settings file never breaks the legacy path.
        std::fs::write(directory.join(SETTINGS_FILE_NAME), "garbage").unwrap();
        let loaded = load_settings(&directory).unwrap();
        assert_eq!(loaded.parsed.settings.language, Language::English);
        std::fs::remove_dir_all(&directory).unwrap();
    }
}
