//! The UX-9 menu: a sidebar of tabs (Connect, Stream, Display, Stats,
//! Connection, General) and one page per tab.
//!
//! Pages follow the two-pass contract of `snail_ui::Panel`: they describe
//! the screen from [`MenuModel`], write edits straight into it during the
//! interact pass and report everything else in [`ScreenActions`].

use snail_protocol::{SettingApply, SettingId, SettingRange, SettingValue};
use snail_ui::{
    Align, ClusterDrop, Color, Language, ListItem, Pill, Rect, RulerScale, TextId, TextRole, Theme,
    ToastKind, Ui, FIELD_ROW, LATENCY_WINDOW, MODULE_HEAD, RULE, RULER, STOP_SCALE,
};

use super::model::{
    parse_manual_ip, ConnectRequest, MenuModel, RemoteAvailability, ScreenActions, StatsView, Tab,
    LANGUAGES, PRESETS,
};
use super::rocio::{Bubble, LENS_PX};
use crate::connection::{ConnectionIssue, ConnectionPhase, ConnectionStatus};
use crate::settings::{Brightness, MenuHold};

const RESAMPLE_NAMES: [&str; 4] = ["Lanczos", "Bil. + CAS", "Bilinear", "SGSR"];

/// What the connection card shows.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum MenuStatus {
    /// The network worker could not start: the app runs without networking.
    NotConfigured,
    /// The settings file was rejected at startup (defaults in use).
    SettingsRejected,
    Connection(ConnectionStatus),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Tone {
    Good,
    Neutral,
    Warning,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum Message {
    Text(TextId),
    /// Untranslated detail from the network worker.
    Raw(String),
}

/// Status card content, independent of drawing (tested on its own).
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct StatusView {
    pub title: TextId,
    pub tone: Tone,
    pub server: Option<String>,
    pub protocol: Option<(u16, u16)>,
    /// The worker keeps retrying after a failure.
    pub retrying: bool,
    pub notice: Option<(ToastKind, Message)>,
}

fn issue_message(issue: &ConnectionIssue) -> Message {
    Message::Text(match issue {
        ConnectionIssue::ServerNotRunning => TextId::IssueServerNotRunning,
        ConnectionIssue::ServerUnreachable => TextId::IssueServerUnreachable,
        ConnectionIssue::ServerNotResponding => TextId::IssueServerNotResponding,
        ConnectionIssue::ServerRejectedVersion { .. }
        | ConnectionIssue::ServerProtocolUnsupported { .. }
        | ConnectionIssue::IncompatibleServer => TextId::IssueProtocolUnsupported,
        ConnectionIssue::ConnectionLost => TextId::IssueConnectionLost,
        ConnectionIssue::ServerClosedSession => TextId::IssueServerClosedSession,
        ConnectionIssue::Other(detail) => return Message::Raw(detail.clone()),
    })
}

pub(crate) fn describe(status: &MenuStatus) -> StatusView {
    let status = match status {
        MenuStatus::NotConfigured => {
            return StatusView {
                title: TextId::NotConnected,
                tone: Tone::Neutral,
                server: None,
                protocol: None,
                retrying: false,
                notice: None,
            }
        }
        MenuStatus::SettingsRejected => {
            return StatusView {
                title: TextId::NotConnected,
                tone: Tone::Warning,
                server: None,
                protocol: None,
                retrying: false,
                notice: Some((ToastKind::Error, Message::Text(TextId::SettingsUnreadable))),
            }
        }
        MenuStatus::Connection(status) => status,
    };
    let established = matches!(
        status.phase,
        ConnectionPhase::SyncingClock
            | ConnectionPhase::WaitingForStream
            | ConnectionPhase::Streaming
    );
    let failing = !established && status.issue.is_some();
    let (title, tone) = match status.phase {
        ConnectionPhase::Connecting | ConnectionPhase::Retrying if failing => {
            (TextId::StateCannotConnect, Tone::Warning)
        }
        ConnectionPhase::Connecting | ConnectionPhase::Retrying => {
            (TextId::StateConnecting, Tone::Neutral)
        }
        ConnectionPhase::SyncingClock => (TextId::StateSyncingClock, Tone::Neutral),
        ConnectionPhase::WaitingForStream => (TextId::StateWaitingForStream, Tone::Neutral),
        ConnectionPhase::Streaming => (TextId::StateStreaming, Tone::Good),
        ConnectionPhase::Idle => (TextId::NotConnected, Tone::Neutral),
        ConnectionPhase::Stopped => (TextId::StateStopped, Tone::Neutral),
    };
    let notice = if failing {
        status
            .issue
            .as_ref()
            .map(|issue| (ToastKind::Warning, issue_message(issue)))
    } else if established && status.compatibility_mode {
        Some((
            ToastKind::Warning,
            Message::Text(TextId::StateCompatibilityMode),
        ))
    } else if status.phase == ConnectionPhase::Idle {
        Some((ToastKind::Info, Message::Text(TextId::NoServerHint)))
    } else {
        None
    };
    StatusView {
        title,
        tone,
        server: status.server.map(|server| server.to_string()),
        protocol: established
            .then_some(status.negotiated)
            .flatten()
            .map(|version| (version.major, version.minor)),
        retrying: failing,
        notice,
    }
}

fn tone_color(ui: &Ui<'_>, tone: Tone) -> Color {
    let theme = ui.theme();
    match tone {
        Tone::Good => theme.accent,
        Tone::Neutral => theme.text,
        Tone::Warning => theme.warning,
    }
}

const HEADER: f32 = 64.0;
const FOOTER: f32 = 36.0;
const SIDEBAR: f32 = 240.0;
const LABEL: f32 = 36.0;
const CONTROL: f32 = 56.0;
const SLIDER: f32 = 84.0;
/// Height of the Manual IP keypad (four rows).
const KEYPAD: f32 = 4.0 * 104.0;

/// Builds the whole screen.
pub(crate) fn build(ui: &mut Ui<'_>, model: &mut MenuModel, actions: &mut ScreenActions) {
    if model.rocio {
        build_lens(ui, model, actions);
        return;
    }
    let theme = *ui.theme();
    ui.background();
    let mut area = ui.bounds().inset(theme.padding);

    let mut header = area.take_top(HEADER);
    let close = header.take_right(HEADER);
    header.take_right(theme.gap);
    ui.label(
        header,
        TextRole::Title,
        Align::Start,
        ui.tr(TextId::AppTitle),
    );
    actions.close |= ui.close_button("close", close).clicked;
    area.take_top(theme.gap * 2.0);

    let footer = area.take_bottom(FOOTER);
    area.take_bottom(theme.gap);
    ui.label(
        footer,
        TextRole::Dim,
        Align::Start,
        ui.tr(TextId::HoldBToToggle),
    );
    let version = format!("{} {}", ui.tr(TextId::Version), env!("CARGO_PKG_VERSION"));
    ui.label(footer, TextRole::Dim, Align::End, &version);

    let sidebar = area.take_left(SIDEBAR);
    // Brightness is a lens sub-tab only; the flat panel shows it on General.
    let labels: Vec<&str> = Tab::ALL[..Tab::SIDEBAR]
        .iter()
        .map(|tab| ui.tr(tab.label()))
        .collect();
    let mut row = if model.current_tab() == Tab::Brightness {
        tab_index(Tab::General)
    } else {
        model.tab
    };
    if ui.tabs("tabs", sidebar, &labels, &mut row).changed {
        model.tab = row;
        actions.tab_changed = true;
        model.connect.manual = None;
    }
    let area = page_area(&theme, false, ui.bounds());
    page(ui, area, model, actions);
}

/// Where the page of the current tab goes: right of the sidebar in the
/// flat panel, under the common header in the lens. Shared by [`build`]
/// and the live regions, so both agree.
fn page_area(theme: &Theme, rocio: bool, bounds: Rect) -> Rect {
    if rocio {
        let mut area = LENS_PX.inset(theme.padding);
        area.take_top(LENS_HEADER);
        area.take_top(theme.gap);
        return area;
    }
    let mut area = bounds.inset(theme.padding);
    area.take_top(HEADER);
    area.take_top(theme.gap * 2.0);
    area.take_bottom(FOOTER);
    area.take_bottom(theme.gap);
    area.take_left(SIDEBAR);
    area.take_left(theme.padding);
    area
}

/// Height of the lens header: the title line and the status sentence.
const LENS_HEADER: f32 = 76.0;
/// Title line of the lens header.
const LENS_TITLE_LINE: f32 = 44.0;
/// Diameter of the lens close button.
const LENS_CLOSE: f32 = 60.0;
/// Width and height of the sub-tabs, right of the title.
const LENS_TABS_W: f32 = 320.0;
const LENS_TABS_H: f32 = 56.0;

/// The «Rocío» lens (BUB-6): the screen of the active drop on a plate over
/// [`LENS_PX`], under the common header (HUD-2).
fn build_lens(ui: &mut Ui<'_>, model: &mut MenuModel, actions: &mut ScreenActions) {
    let theme = *ui.theme();
    // The plan's 92 % plate: the game shows a little through the lens.
    ui.plate(LENS_PX, theme.background.with_alpha(235));
    let header = Rect::new(
        LENS_PX.x + theme.padding,
        LENS_PX.y + theme.padding,
        LENS_PX.w - theme.padding * 2.0,
        LENS_HEADER,
    );
    lens_header(ui, header, model, actions);
    let area = page_area(&theme, true, ui.bounds());
    if actions.tab_changed {
        // The page of the other sub-tab fades in (HUD-9).
        ui.cross_fade(area, theme.background.with_alpha(235));
    }
    page(ui, area, model, actions);
}

/// The header every lens screen shares: the drop's name, the connection as
/// a sentence under it, the sub-tabs when the drop groups two tabs, and
/// close. Recentering lives on the watch («Monitor»), not here.
fn lens_header(ui: &mut Ui<'_>, rect: Rect, model: &mut MenuModel, actions: &mut ScreenActions) {
    let theme = *ui.theme();
    let mut header = rect;
    let close = header.take_right(LENS_CLOSE);
    let close = Rect::new(
        close.x,
        close.center().y - LENS_CLOSE * 0.5,
        LENS_CLOSE,
        LENS_CLOSE,
    );
    actions.close |= ui.close_button("close", close).clicked;
    header.take_right(theme.gap * 2.0);

    let bubble = Bubble::of_tab(model.current_tab());
    let tabs = bubble.tabs();
    if tabs.len() > 1 {
        let slot = header.take_right(LENS_TABS_W.min(header.w * 0.5));
        header.take_right(theme.gap * 2.0);
        let segments = Rect::new(
            slot.x,
            slot.center().y - LENS_TABS_H * 0.5,
            slot.w,
            LENS_TABS_H,
        );
        let labels: Vec<&str> = tabs.iter().map(|tab| ui.tr(tab.label())).collect();
        // One widget per drop: another drop's tabs start at rest.
        let key = format!("lens_tabs_{}", bubble.index());
        let mut selected = tabs
            .iter()
            .position(|tab| *tab == model.current_tab())
            .unwrap_or(0);
        if ui
            .liquid_select(&key, segments, &labels, &mut selected)
            .changed
        {
            model.tab = tab_index(tabs[selected]);
            actions.tab_changed = true;
            model.connect.manual = None;
        }
    }
    let title = header.take_top(LENS_TITLE_LINE);
    ui.label(title, TextRole::Title, Align::Start, ui.tr(bubble.label()));
    let (tone, sentence) = status_sentence(ui, model);
    ui.status_line(header, tone, &sentence);
}

/// The connection in one line for the lens header («Transmitiendo · ESTUDIO»)
/// and the color of its dot: the accent only while streaming.
fn status_sentence(ui: &Ui<'_>, model: &MenuModel) -> (Color, String) {
    let theme = ui.theme();
    let view = describe(&model.status);
    let tone = match view.tone {
        Tone::Good => theme.accent_ink,
        Tone::Neutral => theme.text_dim,
        Tone::Warning => theme.warning,
    };
    // The long «Connected. Waiting for…» belongs to the PC screen.
    let state = match view.title {
        TextId::StateWaitingForStream => ui.tr(TextId::StateWaitingShort),
        title => ui.tr(title),
    };
    let sentence = match model.connect.target {
        Some(endpoints) => {
            let pc = model
                .connect
                .name_of(endpoints)
                .map(str::to_owned)
                .unwrap_or_else(|| endpoints.control.ip().to_string());
            format!("{state} · {pc}")
        }
        None => state.to_owned(),
    };
    (tone, sentence)
}

pub(crate) fn tab_index(tab: Tab) -> usize {
    Tab::ALL.iter().position(|other| *other == tab).unwrap_or(0)
}

/// The page of the current tab in `area`.
fn page(ui: &mut Ui<'_>, area: Rect, model: &mut MenuModel, actions: &mut ScreenActions) {
    if model.rocio {
        // The lens merges Connect and Connection into the PC screen and
        // shows Stats as Pulso (HUD-6); the flat panel keeps its pages.
        match model.current_tab() {
            Tab::Connect | Tab::Connection if model.connect.manual.is_none() => {
                return ui.scope("pc", |ui| pc_screen(ui, area, model, actions));
            }
            Tab::Connection => {
                return ui.scope("connect", |ui| connect_page(ui, area, model, actions));
            }
            Tab::Stats => return pulso_screen(ui, area, model),
            // Imagen speaks Instrumento, Audio is two level drops (HUD-7).
            Tab::Stream => return ui.scope("stream", |ui| stream_screen(ui, area, model)),
            Tab::Display => {
                return ui.scope("display", |ui| display_screen(ui, area, model, actions));
            }
            Tab::Audio => return ui.scope("audio", |ui| audio_screen(ui, area, model)),
            // Settings in Gota: appearance drops and rows (HUD-8).
            Tab::General => {
                return ui.scope("general", |ui| settings_screen(ui, area, model, actions));
            }
            Tab::Brightness => {
                return ui.scope("brightness", |ui| {
                    brightness_screen(ui, area, model, actions)
                });
            }
            _ => {}
        }
    }
    match model.current_tab() {
        Tab::Connect => ui.scope("connect", |ui| connect_page(ui, area, model, actions)),
        Tab::Stream => ui.scope("stream", |ui| stream_page(ui, area, model)),
        Tab::Audio => ui.scope("audio", |ui| audio_page(ui, area, model)),
        Tab::Display => ui.scope("display", |ui| display_page(ui, area, model, actions)),
        Tab::Desktop => ui.scope("desktop", |ui| desktop_page(ui, area, model, actions)),
        Tab::Stats => stats_page(ui, area, model),
        Tab::Connection => connection_page(ui, area, &model.status),
        Tab::General | Tab::Brightness => {
            ui.scope("general", |ui| general_page(ui, area, model, actions))
        }
    }
}

fn message_text(ui: &Ui<'_>, message: &Message) -> String {
    match message {
        Message::Text(id) => ui.tr(*id).to_owned(),
        Message::Raw(text) => text.clone(),
    }
}

/// Label on the left of `rect` and a dim hint on the right.
fn heading(ui: &mut Ui<'_>, rect: Rect, label: TextId, hint: Option<TextId>) {
    ui.label(rect, TextRole::Body, Align::Start, ui.tr(label));
    if let Some(hint) = hint {
        ui.label(rect, TextRole::Dim, Align::End, ui.tr(hint));
    }
}

fn apply_hint(apply: Option<SettingApply>) -> Option<TextId> {
    match apply? {
        SettingApply::RestartsStream => Some(TextId::RestartsStream),
        SettingApply::NextLaunch => Some(TextId::AppliesNextServerStart),
        SettingApply::Live | SettingApply::ClientOnly => None,
    }
}

// ---------------------------------------------------------------- Connect

fn connect_page(ui: &mut Ui<'_>, rect: Rect, model: &mut MenuModel, actions: &mut ScreenActions) {
    if model.connect.manual.is_some() {
        manual_ip_page(ui, rect, model, actions);
        return;
    }
    let theme = *ui.theme();
    let mut area = rect;
    let mut left = area.take_left(((area.w - theme.padding) * 0.55).round());
    area.take_left(theme.padding);

    let title = left.take_top(LABEL + 4.0);
    ui.label(
        title,
        TextRole::BodyStrong,
        Align::Start,
        ui.tr(TextId::PcsOnNetwork),
    );
    left.take_top(theme.gap);
    if model.connect.servers.is_empty() {
        ui.card(left);
        let mut inner = left.inset(theme.padding);
        let searching = inner.take_top(LABEL + 8.0);
        ui.label(
            searching,
            TextRole::Body,
            Align::Start,
            ui.tr(TextId::StateSearching),
        );
        ui.paragraph(inner, TextRole::Dim, ui.tr(TextId::NoPcsFound));
    } else {
        let subtitles: Vec<String> = model
            .connect
            .servers
            .iter()
            .map(|server| {
                let state = match server.protocol {
                    None => ui.tr(TextId::ServerIncompatible).to_owned(),
                    Some(_) if server.busy => ui.tr(TextId::ServerBusy).to_owned(),
                    Some(version) => format!(
                        "{} {}.{}",
                        ui.tr(TextId::Protocol),
                        version.major,
                        version.minor
                    ),
                };
                format!("{} · {state}", server.endpoints.control.ip())
            })
            .collect();
        let items: Vec<ListItem<'_>> = model
            .connect
            .servers
            .iter()
            .zip(&subtitles)
            .map(|(server, subtitle)| ListItem {
                title: &server.name,
                subtitle: Some(subtitle),
            })
            .collect();
        let mut selected = model
            .connect
            .servers
            .iter()
            .position(|server| Some(server.endpoints) == model.connect.target);
        if ui.list("servers", left, &items, &mut selected).changed {
            // A PC without a common protocol cannot be connected to.
            let chosen = selected.and_then(|index| model.connect.servers.get(index));
            if let Some(server) = chosen.filter(|server| server.protocol.is_some()) {
                actions.connect = Some(ConnectRequest {
                    endpoints: server.endpoints,
                    server_id: Some(server.server_id),
                });
            }
        }
    }

    current_pc_card(ui, area, model, actions);
}

fn current_pc_card(
    ui: &mut Ui<'_>,
    rect: Rect,
    model: &mut MenuModel,
    actions: &mut ScreenActions,
) {
    let theme = *ui.theme();
    ui.card(rect);
    let mut inner = rect.inset(theme.padding);
    let view = describe(&model.status);
    let heading_rect = inner.take_top(LABEL);
    ui.label(
        heading_rect,
        TextRole::Dim,
        Align::Start,
        ui.tr(TextId::CurrentPc),
    );
    let title = inner.take_top(48.0);
    let color = tone_color(ui, view.tone);
    ui.label_colored(title, TextRole::BodyStrong, color, ui.tr(view.title));
    if let Some(endpoints) = model.connect.target.or(model.connect.remembered) {
        let line = inner.take_top(LABEL);
        let address = endpoints.control.ip().to_string();
        let text = match model.connect.name_of(endpoints) {
            Some(name) => format!("{name} · {address}"),
            None => address,
        };
        ui.label(line, TextRole::Body, Align::Start, &text);
    }

    let toggle = inner.take_bottom(theme.row_height);
    actions.autoconnect_changed |= ui
        .toggle(
            "autoconnect",
            toggle,
            ui.tr(TextId::AutoConnect),
            &mut model.connect.autoconnect,
        )
        .changed;
    inner.take_bottom(theme.gap);
    let manual = inner.take_bottom(CONTROL);
    if ui.button("manual", manual, ui.tr(TextId::ManualIp)).clicked {
        model.connect.manual = Some(String::new());
        model.connect.manual_invalid = false;
    }
    inner.take_bottom(theme.gap);
    let main = inner.take_bottom(CONTROL);
    if model.connect.target.is_some() {
        actions.disconnect |= ui
            .button("disconnect", main, ui.tr(TextId::Disconnect))
            .clicked;
    } else if let Some(remembered) = model.connect.remembered {
        if ui
            .primary_button("reconnect", main, ui.tr(TextId::Connect))
            .clicked
        {
            actions.connect = Some(ConnectRequest {
                endpoints: remembered,
                server_id: model.connect.remembered_id,
            });
        }
    }
    inner.take_bottom(theme.gap);
    if let Some((kind, message)) = &view.notice {
        let notice = inner.take_bottom(inner.h.min(96.0));
        let text = message_text(ui, message);
        ui.notice(notice, *kind, &text);
    }
}

fn manual_ip_page(ui: &mut Ui<'_>, rect: Rect, model: &mut MenuModel, actions: &mut ScreenActions) {
    let theme = *ui.theme();
    let mut area = rect;
    let mut left = area.take_left(((area.w - theme.padding) * 0.5).round());
    area.take_left(theme.padding);
    let invalid = model.connect.manual_invalid;
    let Some(text) = model.connect.manual.as_mut() else {
        return;
    };

    let title = left.take_top(LABEL + 4.0);
    ui.label(
        title,
        TextRole::BodyStrong,
        Align::Start,
        ui.tr(TextId::EnterIp),
    );
    left.take_top(theme.gap);
    let field = left.take_top(72.0);
    ui.card(field);
    let (shown, role) = if text.is_empty() {
        ("0.0.0.0", TextRole::Dim)
    } else {
        (text.as_str(), TextRole::Title)
    };
    ui.label(
        field.inset_xy(theme.padding, 0.0),
        role,
        Align::Start,
        shown,
    );
    left.take_top(theme.gap);
    if invalid {
        let notice = left.take_top(64.0);
        ui.notice(notice, ToastKind::Warning, ui.tr(TextId::InvalidIp));
    }

    let [cancel, connect] = left.take_bottom(CONTROL).columns::<2>(theme.gap);
    let mut close = ui.button("cancel", cancel, ui.tr(TextId::Cancel)).clicked;
    let mut now_invalid = invalid;
    if ui
        .primary_button("connect", connect, ui.tr(TextId::Connect))
        .clicked
    {
        match parse_manual_ip(text) {
            Some(endpoints) => {
                actions.connect = Some(ConnectRequest {
                    endpoints,
                    server_id: None,
                });
                close = true;
            }
            None => now_invalid = true,
        }
    }

    let keypad = Rect::new(area.x, area.y, area.w, area.h.min(KEYPAD));
    if ui.keypad("keypad", keypad, text, 15).changed {
        now_invalid = false;
    }
    model.connect.manual_invalid = now_invalid;
    if close {
        model.connect.manual = None;
    }
}

// ----------------------------------------------------------------- Stream

fn unavailable_card(ui: &mut Ui<'_>, rect: Rect, text: TextId) {
    let theme = *ui.theme();
    let card = Rect::new(rect.x, rect.y, rect.w, rect.h.min(160.0));
    ui.card(card);
    ui.paragraph(card.inset(theme.padding), TextRole::Body, ui.tr(text));
}

fn stream_page(ui: &mut Ui<'_>, rect: Rect, model: &mut MenuModel) {
    let theme = *ui.theme();
    let unavailable = match model.remote.availability(&model.status) {
        RemoteAvailability::Ready => None,
        RemoteAvailability::NotConnected => Some(TextId::ConnectToChangeSettings),
        RemoteAvailability::PcTooOld => Some(TextId::PcTooOldForSettings),
        RemoteAvailability::Loading => Some(TextId::LoadingSettings),
    };
    if let Some(text) = unavailable {
        unavailable_card(ui, rect, text);
        return;
    }
    let remote = &mut model.remote;
    let mut area = rect;
    let auto_drs = remote.bool(SettingId::AUTO_DRS).unwrap_or(false);
    let drs_bounds = remote
        .u32(SettingId::DRS_MIN_PERCENT)
        .zip(remote.u32(SettingId::DRS_MAX_PERCENT));

    // Preset: resolution, bitrate and resampling together.
    let restart = apply_hint(remote.descriptor(SettingId::EYE_WIDTH).map(|d| d.apply));
    let quality_hint = if auto_drs {
        Some(TextId::AutoDrsMayLowerQuality)
    } else {
        restart
    };
    heading(
        ui,
        area.take_top(LABEL),
        TextId::QualityPreset,
        quality_hint,
    );
    let names: Vec<&str> = PRESETS
        .iter()
        .map(|preset| ui.tr(preset.name))
        .chain([ui.tr(TextId::PresetCustom)])
        .collect();
    let mut preset = remote.preset().unwrap_or(PRESETS.len());
    if ui
        .segmented("preset", area.take_top(CONTROL), &names, &mut preset)
        .changed
    {
        remote.apply_preset(preset);
    }
    area.take_top(theme.gap);

    // Bitrate and render scale.
    let [bitrate_rect, scale_rect] = area.take_top(SLIDER).columns::<2>(theme.padding);
    if let (Some(kbps), Some((min, max, _))) = (
        remote.u32(SettingId::BITRATE_KBPS),
        remote.u32_range(SettingId::BITRATE_KBPS),
    ) {
        let mut mbps = kbps as f32 / 1_000.0;
        let text = format!("{mbps:.0} Mbps");
        let (min, max) = (min as f32 / 1_000.0, max as f32 / 1_000.0);
        if ui
            .slider(
                "bitrate",
                bitrate_rect,
                ui.tr(TextId::Bitrate),
                &text,
                &mut mbps,
                min,
                max,
                1.0,
            )
            .changed
        {
            remote.edit(
                SettingId::BITRATE_KBPS,
                SettingValue::U32((mbps * 1_000.0).round() as u32),
            );
        }
    }
    if let (Some(percent), Some((min, max, step))) = (
        remote.u32(SettingId::RENDER_SCALE_PERCENT),
        remote.u32_range(SettingId::RENDER_SCALE_PERCENT),
    ) {
        let mut value = percent as f32;
        let text = if auto_drs {
            let (lo, hi) = drs_bounds.unwrap_or((min, max));
            format!("{} ({lo}-{hi} %)", ui.tr(TextId::Auto))
        } else {
            format!("{percent} %")
        };
        if ui
            .slider(
                "scale",
                scale_rect,
                ui.tr(TextId::RenderScale),
                &text,
                &mut value,
                min as f32,
                max as f32,
                step as f32,
            )
            .changed
        {
            remote.edit(
                SettingId::RENDER_SCALE_PERCENT,
                SettingValue::U32(value.round() as u32),
            );
        }
    }
    area.take_top(theme.gap);

    // Switches.
    let [abr_rect, drs_rect] = area.take_top(theme.row_height).columns::<2>(theme.padding);
    for (key, id, label, rect) in [
        ("abr", SettingId::ABR, TextId::AdaptiveBitrate, abr_rect),
        ("drs", SettingId::AUTO_DRS, TextId::AutoDrs, drs_rect),
    ] {
        if let Some(mut value) = remote.bool(id) {
            if ui.toggle(key, rect, ui.tr(label), &mut value).changed {
                remote.edit(id, SettingValue::Bool(value));
            }
        }
    }
    area.take_top(theme.gap);

    // Choices.
    let codec_names = ["Auto", "H.264", "HEVC"];
    for (key, id, label, names) in [
        ("codec", SettingId::CODEC, TextId::Codec, &codec_names[..]),
        (
            "resample",
            SettingId::RESAMPLE,
            TextId::Resampling,
            &RESAMPLE_NAMES[..],
        ),
    ] {
        let (Some(choice), Some(descriptor)) = (remote.choice(id), remote.descriptor(id)) else {
            continue;
        };
        let SettingRange::Enum { options } = descriptor.range else {
            continue;
        };
        let options = usize::from(options).min(names.len());
        let hint = apply_hint(Some(descriptor.apply));
        heading(ui, area.take_top(LABEL), label, hint);
        let mut selected = usize::from(choice);
        if ui
            .segmented(
                key,
                area.take_top(CONTROL),
                &names[..options],
                &mut selected,
            )
            .changed
        {
            if let Ok(selected) = u8::try_from(selected) {
                remote.edit(id, SettingValue::Enum(selected));
            }
        }
        area.take_top(theme.gap);
    }

    // Resolution in use, then the outcome of the last change.
    if let (Some(width), Some(height)) = (
        remote.u32(SettingId::EYE_WIDTH),
        remote.u32(SettingId::EYE_HEIGHT),
    ) {
        let hz = remote
            .u32(SettingId::REFRESH_HZ)
            .map(|hz| format!(" · {hz} Hz"))
            .unwrap_or_default();
        let drs_suffix = if auto_drs {
            let bounds = drs_bounds
                .or_else(|| {
                    remote
                        .u32_range(SettingId::RENDER_SCALE_PERCENT)
                        .map(|(min, max, _)| (min, max))
                })
                .map(|(lo, hi)| format!(" {lo}-{hi} %"))
                .unwrap_or_default();
            format!(" · {}{bounds}", ui.tr(TextId::AutoDrs))
        } else {
            remote
                .u32(SettingId::RENDER_SCALE_PERCENT)
                .filter(|&pct| pct != 100)
                .map(|pct| format!(" · {pct} %"))
                .unwrap_or_default()
        };
        let text = format!(
            "{} {width} × {height}{hz}{drs_suffix}",
            ui.tr(TextId::ResolutionPerEye)
        );
        let line = area.take_top(LABEL);
        if auto_drs {
            ui.label_colored(line, TextRole::Dim, theme.warning, &text);
        } else {
            ui.label(line, TextRole::Dim, Align::Start, &text);
        }
    }
    if let Some((kind, text)) = remote.notice() {
        let notice = area.take_bottom(area.h.min(56.0));
        ui.toast(notice, kind, ui.tr(text));
    }
}

// ------------------------------------------------------------------ Audio

fn audio_page(ui: &mut Ui<'_>, rect: Rect, model: &mut MenuModel) {
    let theme = *ui.theme();
    let unavailable = match model.remote.availability(&model.status) {
        RemoteAvailability::Ready => None,
        RemoteAvailability::NotConnected => Some(TextId::ConnectToChangeSettings),
        RemoteAvailability::PcTooOld => Some(TextId::PcTooOldForSettings),
        RemoteAvailability::Loading => Some(TextId::LoadingSettings),
    };
    if let Some(text) = unavailable {
        unavailable_card(ui, rect, text);
        return;
    }
    let remote = &mut model.remote;
    let has_audio = remote.bool(SettingId::AUDIO_ENABLED).is_some()
        || remote.bool(SettingId::MIC_ENABLED).is_some()
        || remote.u32(SettingId::AUDIO_VOLUME_PERCENT).is_some()
        || remote.u32(SettingId::MIC_GAIN_PERCENT).is_some();
    if !has_audio {
        unavailable_card(ui, rect, TextId::AudioUnavailable);
        return;
    }
    let mut area = rect;

    // Audio & microphone enable switches (v0.9).
    if remote.bool(SettingId::AUDIO_ENABLED).is_some()
        || remote.bool(SettingId::MIC_ENABLED).is_some()
    {
        let [audio_rect, mic_rect] = area.take_top(theme.row_height).columns::<2>(theme.padding);
        for (key, id, label, rect) in [
            ("audio", SettingId::AUDIO_ENABLED, TextId::Audio, audio_rect),
            ("mic", SettingId::MIC_ENABLED, TextId::Microphone, mic_rect),
        ] {
            if let Some(mut value) = remote.bool(id) {
                if ui.toggle(key, rect, ui.tr(label), &mut value).changed {
                    remote.edit(id, SettingValue::Bool(value));
                }
            }
        }
        area.take_top(theme.gap * 2.0);
    }

    // Audio playback volume (0..=150%) and microphone gain (0..=200%).
    if remote.u32(SettingId::AUDIO_VOLUME_PERCENT).is_some()
        || remote.u32(SettingId::MIC_GAIN_PERCENT).is_some()
    {
        let [vol_rect, gain_rect] = area.take_top(SLIDER).columns::<2>(theme.padding);
        for (key, id, label, rect) in [
            (
                "audio-volume",
                SettingId::AUDIO_VOLUME_PERCENT,
                TextId::AudioVolume,
                vol_rect,
            ),
            (
                "mic-gain",
                SettingId::MIC_GAIN_PERCENT,
                TextId::MicGain,
                gain_rect,
            ),
        ] {
            if let (Some(percent), Some((min, max, step))) = (remote.u32(id), remote.u32_range(id))
            {
                let mut value = percent as f32;
                let text = format!("{percent} %");
                if ui
                    .slider(
                        key,
                        rect,
                        ui.tr(label),
                        &text,
                        &mut value,
                        min as f32,
                        max as f32,
                        step as f32,
                    )
                    .changed
                {
                    remote.edit(id, SettingValue::U32(value.round() as u32));
                }
            }
        }
        area.take_top(theme.gap);
    }

    if let Some((kind, text)) = remote.notice() {
        let notice = area.take_bottom(area.h.min(56.0));
        ui.toast(notice, kind, ui.tr(text));
    }
}

// ---------------------------------------------------------------- Display

fn display_page(ui: &mut Ui<'_>, rect: Rect, model: &mut MenuModel, actions: &mut ScreenActions) {
    let theme = *ui.theme();
    let mut area = rect;

    heading(ui, area.take_top(LABEL), TextId::RefreshRate, None);
    let supported = model.display_refresh.supported().to_vec();
    if supported.is_empty() {
        let notice = area.take_top(64.0);
        ui.notice(notice, ToastKind::Info, ui.tr(TextId::RefreshUnavailable));
    } else {
        let names: Vec<String> = supported
            .iter()
            .map(|hz| format!("{} Hz", hz.round()))
            .collect();
        let names: Vec<&str> = names.iter().map(String::as_str).collect();
        let current = model.display_refresh.current_hz;
        let mut selected = supported
            .iter()
            .position(|hz| (hz - current).abs() < 0.5)
            .unwrap_or(usize::MAX);
        if ui
            .segmented("refresh", area.take_top(CONTROL), &names, &mut selected)
            .changed
        {
            if let Some(&hz) = supported.get(selected) {
                actions.refresh_hz = Some(hz);
                model.display_refresh.current_hz = hz;
            }
        }
    }
    area.take_top(theme.gap * 2.0);

    let restart = (model.optics != model.startup_optics).then_some(TextId::AppliesNextAppStart);
    heading(ui, area.take_top(LABEL), TextId::Optics, restart);
    let names = [ui.tr(TextId::OpticsNominal), ui.tr(TextId::OpticsHeadset)];
    actions.optics_changed |= ui
        .segmented("optics", area.take_top(CONTROL), &names, &mut model.optics)
        .changed;
    area.take_top(theme.gap * 2.0);
    desktop_video_section(ui, &mut area, model);
}

/// Settings 22–23: size and bitrate of the desktop video (the in-VR
/// desktop layer and desktop mode). Shown when the PC lists them.
fn desktop_video_section(ui: &mut Ui<'_>, area: &mut Rect, model: &mut MenuModel) {
    let theme = *ui.theme();
    if model.remote.availability(&model.status) != RemoteAvailability::Ready {
        return;
    }
    let remote = &mut model.remote;
    let resolution = remote
        .choice(SettingId::DESKTOP_RESOLUTION)
        .zip(remote.descriptor(SettingId::DESKTOP_RESOLUTION));
    let bitrate = remote
        .u32(SettingId::DESKTOP_BITRATE_KBPS)
        .zip(remote.u32_range(SettingId::DESKTOP_BITRATE_KBPS));
    if resolution.is_none() && bitrate.is_none() {
        return;
    }
    heading(ui, area.take_top(LABEL), TextId::DesktopVideo, None);
    if let Some((choice, descriptor)) = resolution {
        let names = [
            ui.tr(TextId::DesktopResolutionNative),
            "900p",
            "720p",
            "540p",
        ];
        let options = match descriptor.range {
            SettingRange::Enum { options } => usize::from(options).min(names.len()),
            _ => 0,
        };
        if options > 0 {
            let line = area.take_top(LABEL);
            ui.label(
                line,
                TextRole::Dim,
                Align::Start,
                ui.tr(TextId::DesktopResolution),
            );
            let mut selected = usize::from(choice);
            if ui
                .segmented(
                    "desktop_resolution",
                    area.take_top(CONTROL),
                    &names[..options],
                    &mut selected,
                )
                .changed
            {
                if let Ok(selected) = u8::try_from(selected) {
                    remote.edit(SettingId::DESKTOP_RESOLUTION, SettingValue::Enum(selected));
                }
            }
            area.take_top(theme.gap);
        }
    }
    if let Some((kbps, (min, max, _))) = bitrate {
        let mut mbps = kbps as f32 / 1_000.0;
        let text = format!("{mbps:.0} Mbps");
        if ui
            .slider(
                "desktop_bitrate",
                area.take_top(SLIDER),
                ui.tr(TextId::DesktopBitrate),
                &text,
                &mut mbps,
                min as f32 / 1_000.0,
                max as f32 / 1_000.0,
                1.0,
            )
            .changed
        {
            remote.edit(
                SettingId::DESKTOP_BITRATE_KBPS,
                SettingValue::U32((mbps * 1_000.0).round() as u32),
            );
        }
    }
    let hint = area.take_top(LABEL);
    ui.label(
        hint,
        TextRole::Dim,
        Align::Start,
        ui.tr(TextId::DesktopVideoHint),
    );
}

// ---------------------------------------------------------------- Desktop

fn desktop_page(ui: &mut Ui<'_>, rect: Rect, model: &mut MenuModel, actions: &mut ScreenActions) {
    let theme = *ui.theme();
    let mut area = rect;
    let desktop = &mut model.desktop;

    heading(ui, area.take_top(LABEL), TextId::Monitor, None);
    if !desktop.view.available {
        let notice = area.take_top(64.0);
        ui.notice(notice, ToastKind::Info, ui.tr(TextId::DesktopUnavailable));
        let hint = area.take_top(LABEL);
        ui.label(
            hint,
            TextRole::Dim,
            Align::Start,
            ui.tr(TextId::DesktopUnavailableHint),
        );
    } else if desktop.view.monitors.is_empty() {
        let notice = area.take_top(64.0);
        ui.notice(notice, ToastKind::Info, ui.tr(TextId::DesktopNoMonitors));
    } else {
        let names: Vec<String> = desktop
            .view
            .monitors
            .iter()
            .map(|monitor| format!("{} · {}×{}", monitor.name, monitor.width, monitor.height))
            .collect();
        let names: Vec<&str> = names.iter().map(String::as_str).collect();
        let mut selected = desktop
            .view
            .showing
            .and_then(|id| desktop.view.monitors.iter().position(|m| m.id == id))
            .unwrap_or(usize::MAX);
        if ui
            .segmented("monitor", area.take_top(CONTROL), &names, &mut selected)
            .changed
        {
            actions.desktop_source = desktop.view.monitors.get(selected).map(|m| m.id);
        }
        if desktop.view.showing.is_none() {
            let line = area.take_top(LABEL);
            ui.label(
                line,
                TextRole::Dim,
                Align::Start,
                ui.tr(TextId::DesktopVrRunning),
            );
        }
    }
    area.take_top(theme.gap * 2.0);

    let layout = &mut desktop.layout;
    let distance_text = format!("{:.1} m", layout.distance_m);
    let (low, high) = snail_openxr_client::DESKTOP_DISTANCE_RANGE;
    actions.desktop_layout_changed |= ui
        .slider(
            "distance",
            area.take_top(theme.row_height * 1.3),
            ui.tr(TextId::Distance),
            &distance_text,
            &mut layout.distance_m,
            low,
            high,
            0.1,
        )
        .changed;
    let width_text = format!("{:.1} m", layout.width_m);
    let (low, high) = snail_openxr_client::DESKTOP_WIDTH_RANGE;
    actions.desktop_layout_changed |= ui
        .slider(
            "width",
            area.take_top(theme.row_height * 1.3),
            ui.tr(TextId::ScreenSize),
            &width_text,
            &mut layout.width_m,
            low,
            high,
            0.1,
        )
        .changed;
    actions.desktop_layout_changed |= ui
        .toggle(
            "curved",
            area.take_top(theme.row_height),
            ui.tr(TextId::CurvedScreen),
            &mut layout.curved,
        )
        .changed;
    area.take_top(theme.gap);
    let row = area.take_top(CONTROL);
    if desktop.view.overlay_available && desktop.view.showing.is_none() {
        let recenter_w = 240.0_f32.min(row.w * 0.32);
        let recenter_rect = Rect::new(row.x, row.y, recenter_w, row.h);
        let overlay_x = recenter_rect.right() + theme.gap;
        let overlay_rect = Rect::new(overlay_x, row.y, (row.right() - overlay_x).max(0.0), row.h);
        actions.desktop_recenter |= ui
            .button("recenter", recenter_rect, ui.tr(TextId::Recenter))
            .clicked;
        if ui
            .button(
                "toggle_vr_desktop",
                overlay_rect,
                ui.tr(TextId::ToggleVrDesktop),
            )
            .clicked
        {
            actions.toggle_vr_desktop = true;
            actions.close = true;
        }
    } else {
        let button = Rect::new(row.x, row.y, row.w.min(360.0), row.h);
        actions.desktop_recenter |= ui
            .button("recenter", button, ui.tr(TextId::Recenter))
            .clicked;
    }
    if desktop.view.keyboard_available {
        area.take_top(theme.gap);
        let kbd_row = area.take_top(CONTROL);
        let kbd_button = Rect::new(kbd_row.x, kbd_row.y, kbd_row.w.min(420.0), kbd_row.h);
        if ui
            .button(
                "toggle_virtual_keyboard",
                kbd_button,
                ui.tr(TextId::ToggleVirtualKeyboard),
            )
            .clicked
        {
            actions.toggle_keyboard = true;
            actions.close = true;
        }
    }
}

// ----------------------------------------------- Imagen and Audio (lens)

/// Band of the big readout above a stop scale.
const READOUT: f32 = 72.0;
/// Space between the rows of modules, and between their columns.
const MODULE_GAP: f32 = 18.0;
const GUTTER: f32 = 36.0;
/// Room under a ruler for the switch that automates it.
const RULER_SWITCH: f32 = 8.0 + CONTROL;
/// Width of the codec module; resampling gets the rest of the row.
const CODEC_W: f32 = 330.0;
/// Height of the desktop resolution bars' module body.
const DESKTOP_BARS: f32 = 150.0;
/// Line at the bottom of a settings screen with the last change's outcome.
const NOTICE_LINE: f32 = 36.0;
/// Caption over a level drop, the drop's largest diameter and the width of
/// its switch.
const LEVEL_CAPTION: f32 = 44.0;
const LEVEL_DROP: f32 = 380.0;
const LEVEL_SWITCH: f32 = 260.0;

/// Why the PC's settings cannot be shown, if they cannot.
fn remote_unavailable(model: &MenuModel) -> Option<TextId> {
    match model.remote.availability(&model.status) {
        RemoteAvailability::Ready => None,
        RemoteAvailability::NotConnected => Some(TextId::ConnectToChangeSettings),
        RemoteAvailability::PcTooOld => Some(TextId::PcTooOldForSettings),
        RemoteAvailability::Loading => Some(TextId::LoadingSettings),
    }
}

/// A screen that has nothing to set yet says why, in a paragraph (the lens
/// has no cards).
fn lens_unavailable(ui: &mut Ui<'_>, rect: Rect, text: TextId) {
    let theme = *ui.theme();
    let area = rect.inset_xy(0.0, theme.gap * 2.0);
    let width = area.w.min(620.0);
    ui.paragraph(
        Rect::new(area.x, area.y, width, area.h),
        TextRole::Body,
        ui.tr(text),
    );
}

/// The outcome of the last change as a status line: a dim dot while it
/// applies or once applied, the warning dot when the PC refused it.
fn notice_line(ui: &mut Ui<'_>, rect: Rect, notice: Option<(ToastKind, TextId)>) {
    let Some((kind, text)) = notice else {
        return;
    };
    let theme = *ui.theme();
    let tone = match kind {
        ToastKind::Warning | ToastKind::Error => theme.warning,
        _ => theme.text_dim,
    };
    ui.status_line(rect, tone, ui.tr(text));
}

/// When a setting takes effect, short enough for a module's title line.
fn apply_note(apply: Option<SettingApply>) -> Option<TextId> {
    match apply? {
        SettingApply::RestartsStream => Some(TextId::RestartsStream),
        SettingApply::NextLaunch => Some(TextId::OnServerRestart),
        SettingApply::Live | SettingApply::ClientOnly => None,
    }
}

/// Ticks of a ruler over `min..max`: figures on 3 to 5 round values, short
/// ticks between them.
fn ruler_marks(min: f32, max: f32) -> (f32, f32) {
    let span = (max - min).max(1.0);
    let major = [1.0, 2.0, 5.0, 10.0, 20.0, 25.0, 50.0, 100.0, 200.0, 500.0]
        .into_iter()
        .find(|major| span / major <= 5.0)
        .unwrap_or(1_000.0);
    (major / 5.0, major)
}

/// A u32 setting on a ruler, in `unit`s of `divisor` (Mbps from kbps).
/// Returns the new value when dragged.
fn setting_ruler(
    ui: &mut Ui<'_>,
    key: &str,
    rect: Rect,
    value: u32,
    (min, max, step): (u32, u32, u32),
    divisor: f32,
    reference: Option<f32>,
) -> Option<u32> {
    let (min, max) = (min as f32 / divisor, max as f32 / divisor);
    let (minor, major) = ruler_marks(min, max);
    let scale = RulerScale {
        min,
        max,
        step: (step as f32 / divisor).max(1.0),
        minor,
        major,
        reference,
    };
    let mut shown = value as f32 / divisor;
    ui.ruler(key, rect, &mut shown, &scale)
        .changed
        .then(|| (shown * divisor).round() as u32)
}

/// Imagen · Stream (HUD-7): the resolution per eye, big, over the preset's
/// stop scale; bitrate and render scale on rulers, each with the switch
/// that automates it; codec and resampling as liquid selections.
fn stream_screen(ui: &mut Ui<'_>, rect: Rect, model: &mut MenuModel) {
    let theme = *ui.theme();
    if let Some(text) = remote_unavailable(model) {
        return lens_unavailable(ui, rect, text);
    }
    let remote = &mut model.remote;
    let mut area = rect;
    let notice = area.take_bottom(NOTICE_LINE);
    let auto_drs = remote.bool(SettingId::AUTO_DRS).unwrap_or(false);
    let size = remote
        .u32(SettingId::EYE_WIDTH)
        .zip(remote.u32(SettingId::EYE_HEIGHT));

    let module = area.take_top(RULE + MODULE_HEAD + READOUT + STOP_SCALE);
    let mut body = ui.module(module, ui.tr(TextId::QualityPreset), None);
    if auto_drs {
        let text = ui.tr(TextId::AutoDrsMayLowerQuality);
        ui.module_note(module, text, theme.text_dim, Some(theme.warning));
    } else if let Some(note) = apply_note(remote.descriptor(SettingId::EYE_WIDTH).map(|d| d.apply))
    {
        ui.module_note(module, ui.tr(note), theme.text_dim, None);
    }
    let figure = size.map_or_else(|| "-".to_owned(), |(w, h)| format!("{w} × {h}"));
    let readout = body.take_top(READOUT);
    ui.big_readout(readout, &figure, Some(ui.tr(TextId::PerEye)), Align::Start);
    let names: Vec<&str> = PRESETS
        .iter()
        .map(|preset| ui.tr(preset.name))
        .chain([ui.tr(TextId::PresetCustom)])
        .collect();
    let mut preset = remote.preset().unwrap_or(PRESETS.len());
    if ui.stop_scale("preset", body, &names, &mut preset).changed {
        remote.apply_preset(preset);
    }
    area.take_top(MODULE_GAP);

    let row = area.take_top(RULE + MODULE_HEAD + RULER + RULER_SWITCH);
    let [bitrate_rect, scale_rect] = row.columns::<2>(GUTTER);
    // Bitrate: the diamond is what the preset of this resolution sends.
    let bitrate = remote.u32(SettingId::BITRATE_KBPS);
    let readout = bitrate.map(|kbps| format!("{:.0} Mbps", kbps as f32 / 1_000.0));
    let mut body = ui.module(bitrate_rect, ui.tr(TextId::Bitrate), readout.as_deref());
    let ruler = body.take_top(RULER);
    if let (Some(kbps), Some(range)) = (bitrate, remote.u32_range(SettingId::BITRATE_KBPS)) {
        let reference = size
            .and_then(|(w, h)| {
                PRESETS
                    .iter()
                    .find(|preset| preset.eye_width == w && preset.eye_height == h)
            })
            .map(|preset| preset.bitrate_kbps as f32 / 1_000.0);
        if let Some(kbps) = setting_ruler(ui, "bitrate", ruler, kbps, range, 1_000.0, reference) {
            remote.edit(SettingId::BITRATE_KBPS, SettingValue::U32(kbps));
        }
    }
    body.take_top(RULER_SWITCH - CONTROL);
    let abr_rect = body.take_top(CONTROL);
    // Render scale: the diamond marks 100 %.
    let scale = remote.u32(SettingId::RENDER_SCALE_PERCENT);
    let readout = scale.map(|percent| {
        if auto_drs {
            let range = remote
                .u32(SettingId::DRS_MIN_PERCENT)
                .zip(remote.u32(SettingId::DRS_MAX_PERCENT))
                .or_else(|| {
                    remote
                        .u32_range(SettingId::RENDER_SCALE_PERCENT)
                        .map(|(min, max, _)| (min, max))
                });
            match range {
                Some((lo, hi)) => format!("{} {lo}-{hi} %", ui.tr(TextId::Auto)),
                None => ui.tr(TextId::Auto).to_owned(),
            }
        } else {
            format!("{percent} %")
        }
    });
    let mut body = ui.module(scale_rect, ui.tr(TextId::RenderScale), readout.as_deref());
    let ruler = body.take_top(RULER);
    if let (Some(percent), Some(range)) = (scale, remote.u32_range(SettingId::RENDER_SCALE_PERCENT))
    {
        if let Some(percent) = setting_ruler(ui, "scale", ruler, percent, range, 1.0, Some(100.0)) {
            remote.edit(SettingId::RENDER_SCALE_PERCENT, SettingValue::U32(percent));
        }
    }
    body.take_top(RULER_SWITCH - CONTROL);
    let drs_rect = body.take_top(CONTROL);
    for (key, id, label, rect) in [
        ("abr", SettingId::ABR, TextId::AdaptiveBitrate, abr_rect),
        ("drs", SettingId::AUTO_DRS, TextId::AutoDrs, drs_rect),
    ] {
        if let Some(mut value) = remote.bool(id) {
            if ui
                .drop_toggle(key, rect, Some(ui.tr(label)), &mut value)
                .changed
            {
                remote.edit(id, SettingValue::Bool(value));
            }
        }
    }
    area.take_top(MODULE_GAP);

    let mut row = area.take_top(RULE + MODULE_HEAD + CONTROL);
    let codec_rect = row.take_left(CODEC_W.min(row.w * 0.4));
    row.take_left(GUTTER);
    let codec_names = ["Auto", "H.264", "HEVC"];
    for (key, id, label, names, rect) in [
        (
            "codec",
            SettingId::CODEC,
            TextId::Codec,
            &codec_names[..],
            codec_rect,
        ),
        (
            "resample",
            SettingId::RESAMPLE,
            TextId::Resampling,
            &RESAMPLE_NAMES[..],
            row,
        ),
    ] {
        let (Some(choice), Some(descriptor)) = (remote.choice(id), remote.descriptor(id)) else {
            continue;
        };
        let SettingRange::Enum { options } = descriptor.range else {
            continue;
        };
        let options = usize::from(options).min(names.len());
        let body = ui.module(rect, ui.tr(label), None);
        if let Some(note) = apply_note(Some(descriptor.apply)) {
            ui.module_note(rect, ui.tr(note), theme.text_dim, None);
        }
        let mut selected = usize::from(choice);
        if ui
            .liquid_select(key, body, &names[..options], &mut selected)
            .changed
        {
            if let Ok(selected) = u8::try_from(selected) {
                remote.edit(id, SettingValue::Enum(selected));
            }
        }
    }
    notice_line(ui, notice, remote.notice());
}

/// Imagen · Pantalla (HUD-7): the refresh rate, big, over its stop scale;
/// the optics as a liquid selection; with a PC, the desktop video as
/// proportional bars and a ruler.
fn display_screen(ui: &mut Ui<'_>, rect: Rect, model: &mut MenuModel, actions: &mut ScreenActions) {
    let theme = *ui.theme();
    let mut area = rect;
    let notice = area.take_bottom(NOTICE_LINE);
    let row = area.take_top(RULE + MODULE_HEAD + READOUT + STOP_SCALE);
    let [refresh_rect, optics_rect] = row.columns::<2>(GUTTER);

    let mut body = ui.module(refresh_rect, ui.tr(TextId::RefreshRate), None);
    let supported = model.display_refresh.supported().to_vec();
    if supported.is_empty() {
        let text = body.inset_xy(0.0, theme.gap);
        ui.paragraph(text, TextRole::Dim, ui.tr(TextId::RefreshUnavailable));
    } else {
        let current = model.display_refresh.current_hz;
        let figure = if current > 0.5 {
            format!("{:.0}", current.round())
        } else {
            "-".to_owned()
        };
        ui.big_readout(body.take_top(READOUT), &figure, Some("Hz"), Align::Start);
        let names: Vec<String> = supported
            .iter()
            .map(|hz| format!("{:.0}", hz.round()))
            .collect();
        let names: Vec<&str> = names.iter().map(String::as_str).collect();
        let mut selected = supported
            .iter()
            .position(|hz| (hz - current).abs() < 0.5)
            .unwrap_or(usize::MAX);
        if ui
            .stop_scale("refresh", body, &names, &mut selected)
            .changed
        {
            if let Some(&hz) = supported.get(selected) {
                actions.refresh_hz = Some(hz);
                model.display_refresh.current_hz = hz;
            }
        }
    }

    // The optics apply when SnailXR opens again: said in the accent once
    // changed, so it is not missed.
    let mut body = ui.module(optics_rect, ui.tr(TextId::Optics), None);
    if model.optics != model.startup_optics {
        ui.module_note(optics_rect, ui.tr(TextId::OnReopen), theme.accent_ink, None);
    }
    // Level with the big figure on the left.
    body.take_top((READOUT - CONTROL) * 0.5);
    let names = [ui.tr(TextId::OpticsNominal), ui.tr(TextId::OpticsHeadset)];
    actions.optics_changed |= ui
        .liquid_select("optics", body.take_top(CONTROL), &names, &mut model.optics)
        .changed;
    body.take_top(theme.gap * 2.0);
    ui.paragraph(body, TextRole::Dim, ui.tr(TextId::AppliesNextAppStart));
    area.take_top(MODULE_GAP);

    if remote_unavailable(model).is_none() {
        desktop_video_modules(ui, area, model);
        notice_line(ui, notice, model.remote.notice());
    }
}

/// Settings 22–23 in the lens: the desktop resolution as bars as tall as
/// the pixels they send, and its bitrate on a ruler. Shown when the PC
/// lists them.
fn desktop_video_modules(ui: &mut Ui<'_>, rect: Rect, model: &mut MenuModel) {
    let theme = *ui.theme();
    let remote = &mut model.remote;
    let resolution = remote
        .choice(SettingId::DESKTOP_RESOLUTION)
        .zip(remote.descriptor(SettingId::DESKTOP_RESOLUTION));
    let bitrate = remote
        .u32(SettingId::DESKTOP_BITRATE_KBPS)
        .zip(remote.u32_range(SettingId::DESKTOP_BITRATE_KBPS));
    if resolution.is_none() && bitrate.is_none() {
        return;
    }
    let mut area = rect;
    let row = area.take_top(RULE + MODULE_HEAD + DESKTOP_BARS);
    let [bars_rect, bitrate_rect] = row.columns::<2>(GUTTER);
    if let Some((choice, descriptor)) = resolution {
        let options = match descriptor.range {
            SettingRange::Enum { options } => usize::from(options).min(4),
            _ => 0,
        };
        // Pixels sent against the monitor on show (1080p when unknown).
        let view = &model.desktop.view;
        let native = view
            .showing
            .and_then(|id| view.monitors.iter().find(|monitor| monitor.id == id))
            .or(view.monitors.first())
            .map_or(1_080.0, |monitor| monitor.height.max(1) as f32);
        let share = |lines: f32| (lines.min(native) / native).powi(2);
        let items = [
            (ui.tr(TextId::DesktopResolutionNative), 1.0),
            ("900p", share(900.0)),
            ("720p", share(720.0)),
            ("540p", share(540.0)),
        ];
        let body = ui.module(bars_rect, ui.tr(TextId::DesktopResolution), None);
        let mut selected = usize::from(choice);
        if options > 0
            && ui
                .size_bars(
                    "desktop_resolution",
                    body.inset_xy(0.0, 8.0),
                    &items[..options],
                    &mut selected,
                )
                .changed
        {
            if let Ok(selected) = u8::try_from(selected) {
                remote.edit(SettingId::DESKTOP_RESOLUTION, SettingValue::Enum(selected));
            }
        }
    }
    if let Some((kbps, range)) = bitrate {
        let readout = format!("{:.0} Mbps", kbps as f32 / 1_000.0);
        let mut body = ui.module(bitrate_rect, ui.tr(TextId::DesktopBitrate), Some(&readout));
        let ruler = body.take_top(RULER);
        if let Some(kbps) = setting_ruler(ui, "desktop_bitrate", ruler, kbps, range, 1_000.0, None)
        {
            remote.edit(SettingId::DESKTOP_BITRATE_KBPS, SettingValue::U32(kbps));
        }
    }
    area.take_top(theme.gap);
    let hint = area.take_top(NOTICE_LINE);
    ui.label(
        hint,
        TextRole::Dim,
        Align::Start,
        ui.tr(TextId::DesktopVideoHint),
    );
}

/// Audio (HUD-7): «What you hear» and «What you say» as two level drops
/// with the 100 % line, each with its switch under it. The level is the
/// chosen value, not a live signal (plan, decision 4); a switched-off drop
/// drains and keeps its figure, dim, for when it comes back.
fn audio_screen(ui: &mut Ui<'_>, rect: Rect, model: &mut MenuModel) {
    let theme = *ui.theme();
    if let Some(text) = remote_unavailable(model) {
        return lens_unavailable(ui, rect, text);
    }
    let remote = &mut model.remote;
    let levels = [
        (
            "volume",
            SettingId::AUDIO_VOLUME_PERCENT,
            SettingId::AUDIO_ENABLED,
            TextId::WhatYouHear,
            TextId::Audio,
        ),
        (
            "gain",
            SettingId::MIC_GAIN_PERCENT,
            SettingId::MIC_ENABLED,
            TextId::WhatYouSay,
            TextId::Microphone,
        ),
    ];
    let has_audio = levels
        .iter()
        .any(|(_, level, on, ..)| remote.u32(*level).is_some() || remote.bool(*on).is_some());
    if !has_audio {
        return lens_unavailable(ui, rect, TextId::AudioUnavailable);
    }
    let mut area = rect;
    let notice = area.take_bottom(NOTICE_LINE);
    let columns = area.columns::<2>(GUTTER);
    for ((key, level, on, caption, switch), mut column) in levels.into_iter().zip(columns) {
        let title = column.take_top(LEVEL_CAPTION);
        ui.label(title, TextRole::BodyStrong, Align::Center, ui.tr(caption));
        let switch_row = column.take_bottom(CONTROL);
        column.take_bottom(theme.gap);
        column.take_top(theme.gap);
        if let Some(mut value) = remote.bool(on) {
            let width = LEVEL_SWITCH.min(switch_row.w);
            let rect = Rect::new(
                switch_row.center().x - width * 0.5,
                switch_row.y,
                width,
                switch_row.h,
            );
            let key = format!("{key}_on");
            if ui
                .drop_toggle(&key, rect, Some(ui.tr(switch)), &mut value)
                .changed
            {
                remote.edit(on, SettingValue::Bool(value));
            }
        }
        if let (Some(percent), Some((min, max, step))) =
            (remote.u32(level), remote.u32_range(level))
        {
            let enabled = remote.bool(on).unwrap_or(true);
            let diameter = column.w.min(column.h).min(LEVEL_DROP);
            let drop = Rect::new(
                column.center().x - diameter * 0.5,
                column.center().y - diameter * 0.5,
                diameter,
                diameter,
            );
            let mut value = percent as f32;
            let readout = format!("{percent} %");
            let max = max as f32;
            if ui
                .level_drop(
                    key,
                    drop,
                    &readout,
                    &mut value,
                    max,
                    100.0,
                    step.max(1) as f32,
                    enabled,
                )
                .changed
            {
                let percent = (value.round() as u32).max(min);
                remote.edit(level, SettingValue::U32(percent));
            }
        }
    }
    notice_line(ui, notice, remote.notice());
}

// ----------------------------------------------------- Settings (lens)

/// Eyebrow line over the appearance drops.
const SECTION_HEAD: f32 = 36.0;
/// Appearance drops with their names.
const APPEARANCE_DROPS: f32 = 150.0;
/// Width of the controls on the right of the Settings rows.
const SETTINGS_CONTROL: f32 = 540.0;
/// Width of the safeguards switch: narrower than the other controls so its
/// long name fits in every language.
const SAFEGUARDS_CONTROL: f32 = 300.0;
/// Width of the hour format selection beside the watch hand.
const CLOCK_FORMAT_W: f32 = 188.0;

/// Settings in «Gota» (HUD-8): the appearances as real drops, then one row
/// per setting with its control on the right. The hand and the hour format
/// of the watch share a row; the hint about B is the hold time's help.
fn settings_screen(
    ui: &mut Ui<'_>,
    rect: Rect,
    model: &mut MenuModel,
    actions: &mut ScreenActions,
) {
    let theme = *ui.theme();
    let mut area = rect;

    let head = area.take_top(SECTION_HEAD);
    ui.label(
        head,
        TextRole::Eyebrow,
        Align::Start,
        ui.tr(TextId::Appearance),
    );
    let version = format!("{} {}", ui.tr(TextId::Version), env!("CARGO_PKG_VERSION"));
    ui.label(head, TextRole::Dim, Align::End, &version);
    actions.appearance_changed |= ui
        .appearance_drops(
            "appearance",
            area.take_top(APPEARANCE_DROPS),
            &mut model.appearance,
        )
        .changed;
    area.take_top(theme.gap);
    ui.rule(area.take_top(RULE));
    area.take_top(theme.gap);

    // The optional safeguards row (MB-4) shares the page: when the PC has the
    // setting the rows squeeze together (never taller than FIELD_ROW).
    let safeguards = model.remote.bool(SettingId::CONTROLLER_SAFEGUARDS);
    let rows = 5.0 + f32::from(u8::from(safeguards.is_some()));
    let field_row = (area.h / rows).min(FIELD_ROW);
    // Selections are CONTROL tall, centered in their row.
    let inset = (field_row - CONTROL) * 0.5;
    let row = area.take_top(field_row);
    let slot = ui.field_row(row, ui.tr(TextId::Language), None, SETTINGS_CONTROL);
    let names = LANGUAGES.map(Language::native_name);
    actions.language_changed |= ui
        .liquid_select(
            "language",
            slot.inset_xy(0.0, inset),
            &names,
            &mut model.language,
        )
        .changed;

    let row = area.take_top(field_row);
    let help = ui.tr(TextId::HoldBToToggle);
    let slot = ui.field_row(
        row,
        ui.tr(TextId::MenuHoldTime),
        Some(help),
        SETTINGS_CONTROL,
    );
    let readout = format!("{:.1} s", model.hold_seconds);
    actions.hold_changed |= ui
        .liquid_slider(
            "hold",
            slot,
            &readout,
            &mut model.hold_seconds,
            MenuHold::MIN_SECONDS,
            MenuHold::MAX_SECONDS,
            0.5,
        )
        .changed;

    let row = area.take_top(field_row);
    let slot = ui.field_row(row, ui.tr(TextId::WatchShow), None, SETTINGS_CONTROL);
    let shows = [
        ui.tr(TextId::WatchOnLook),
        ui.tr(TextId::WatchAlways),
        ui.tr(TextId::WatchNever),
    ];
    actions.watch_changed |= ui
        .liquid_select(
            "watch",
            slot.inset_xy(0.0, inset),
            &shows,
            &mut model.watch_mode,
        )
        .changed;

    let row = area.take_top(field_row);
    let mut slot = ui.field_row(
        row,
        ui.tr(TextId::WatchHandAndFormat),
        None,
        SETTINGS_CONTROL,
    );
    let format = slot.take_right(CLOCK_FORMAT_W);
    slot.take_right(theme.gap);
    let hands = [ui.tr(TextId::HandLeft), ui.tr(TextId::HandRight)];
    actions.watch_changed |= ui
        .liquid_select(
            "watch_hand",
            slot.inset_xy(0.0, inset),
            &hands,
            &mut model.watch_hand,
        )
        .changed;
    actions.watch_changed |= ui
        .liquid_select(
            "clock",
            format.inset_xy(0.0, inset),
            &["24 h", "12 h"],
            &mut model.clock,
        )
        .changed;

    let row = area.take_top(field_row);
    let help = ui.tr(TextId::ReduceMotionHelp);
    let slot = ui.field_row(
        row,
        ui.tr(TextId::ReduceMotion),
        Some(help),
        SETTINGS_CONTROL,
    );
    actions.motion_changed |= ui
        .drop_toggle("reduce_motion", slot, None, &mut model.reduce_motion)
        .changed;

    // Hold a controller the headset loses sight of (MB-4). Only when the PC
    // has the setting (no capability bit: an older server just lacks the id).
    if let Some(mut value) = safeguards {
        let row = area.take_top(field_row);
        let help = ui.tr(TextId::ControllerSafeguardsHelp);
        let slot = ui.field_row(
            row,
            ui.tr(TextId::ControllerSafeguards),
            Some(help),
            SAFEGUARDS_CONTROL,
        );
        if ui
            .drop_toggle("controller_safeguards", slot, None, &mut value)
            .changed
        {
            model
                .remote
                .edit(SettingId::CONTROLLER_SAFEGUARDS, SettingValue::Bool(value));
        }
    }
}

/// The Brightness sub-tab of Settings (brightness plan): one slider for
/// the VR world, the monitor and the keyboard, and a reset. This menu and
/// the watch never dim, so the slider can always be found again.
fn brightness_screen(
    ui: &mut Ui<'_>,
    rect: Rect,
    model: &mut MenuModel,
    actions: &mut ScreenActions,
) {
    let theme = *ui.theme();
    let mut area = rect;

    let row = area.take_top(FIELD_ROW);
    let help = ui.tr(TextId::VrBrightnessHelp);
    let slot = ui.field_row(
        row,
        ui.tr(TextId::VrBrightness),
        Some(help),
        SETTINGS_CONTROL,
    );
    let readout = format!("{:.0} %", model.brightness);
    actions.brightness_changed |= ui
        .liquid_slider(
            "brightness",
            slot,
            &readout,
            &mut model.brightness,
            Brightness::MIN_PERCENT,
            Brightness::MAX_PERCENT,
            Brightness::STEP_PERCENT,
        )
        .changed;

    area.take_top(theme.gap);
    let mut row = area.take_top(CONTROL);
    let reset = row.take_right(BRIGHTNESS_RESET_W);
    let full = Brightness::default().percent();
    if ui
        .liquid_button(
            "brightness_reset",
            reset,
            ui.tr(TextId::ResetBrightness),
            false,
        )
        .clicked
        && model.brightness != full
    {
        model.brightness = full;
        actions.brightness_changed = true;
    }

    area.take_top(theme.gap * 2.0);
    ui.rule(area.take_top(RULE));
    area.take_top(theme.gap);
    let note = area.take_top(FIELD_ROW);
    ui.paragraph(note, TextRole::Dim, ui.tr(TextId::BrightnessKeepsMenu));
}

/// Width of the Brightness sub-tab's reset button.
const BRIGHTNESS_RESET_W: f32 = 220.0;

// --------------------------------------------------------- PC (lens)

/// Width of the PC screen's left column, where the core sits.
const PC_CORE: f32 = 300.0;
/// Height of a PC pill and of the bottom row.
const PC_PILL: f32 = 76.0;
const PC_BAR: f32 = 64.0;
/// Width of the bottom row's toggle and of its buttons.
const PC_TOGGLE: f32 = 440.0;
const PC_BUTTON: f32 = 220.0;

/// The session reached the PC (also while it waits for a stream).
fn established(status: &MenuStatus) -> bool {
    matches!(
        status,
        MenuStatus::Connection(status) if matches!(
            status.phase,
            ConnectionPhase::SyncingClock
                | ConnectionPhase::WaitingForStream
                | ConnectionPhase::Streaming
        )
    )
}

/// The lens's PC screen (HUD-6): Connect and Connection in one. On the
/// left, the liquid core with the state, the PC and the round trip; on the
/// right, the PCs on the network as pills; at the bottom, «Connect at
/// startup», Manual IP and Connect or Disconnect.
fn pc_screen(ui: &mut Ui<'_>, rect: Rect, model: &mut MenuModel, actions: &mut ScreenActions) {
    let theme = *ui.theme();
    let mut area = rect;
    let mut bar = area.take_bottom(PC_BAR);
    area.take_bottom(theme.gap * 2.0);
    let mut left = area.take_left(PC_CORE);
    area.take_left(theme.gap * 3.0);
    let view = describe(&model.status);

    // The core.
    let core = left.take_top(PC_CORE);
    let connected = established(&model.status) && model.connect.target.is_some();
    let (overline, title, caption) = match model.connect.target {
        Some(endpoints) => {
            let address = endpoints.control.ip().to_string();
            let name = model.connect.name_of(endpoints).map(str::to_owned);
            let overline = if connected {
                ui.tr(TextId::PcConnectedShort).to_owned()
            } else {
                status_state(ui, &view).to_owned()
            };
            let caption = match (connected, model.stats.round_trip_ms, &model.status) {
                (true, Some(ms), _) => format!("{ms:.1} ms {}", ui.tr(TextId::RoundTripShort)),
                (false, _, MenuStatus::Connection(status)) if status.attempt > 1 => {
                    format!("{} {}", ui.tr(TextId::Attempt), status.attempt)
                }
                _ if name.is_some() => address.clone(),
                _ => String::new(),
            };
            (overline, name.unwrap_or(address), caption)
        }
        None => match model.connect.remembered {
            Some(endpoints) => {
                let address = endpoints.control.ip().to_string();
                let name = model.connect.name_of(endpoints).map(str::to_owned);
                let caption = if name.is_some() {
                    address.clone()
                } else {
                    ui.tr(TextId::PickAPc).to_owned()
                };
                (
                    ui.tr(TextId::NotConnected).to_owned(),
                    name.unwrap_or(address),
                    caption,
                )
            }
            None => (
                ui.tr(TextId::NotConnected).to_owned(),
                ui.tr(TextId::NoPc).to_owned(),
                ui.tr(TextId::PickAPc).to_owned(),
            ),
        },
    };
    ui.liquid_core(core, &overline, &title, &caption);
    if let Some((_, message)) = &view.notice {
        left.take_top(theme.gap * 2.0);
        let text = message_text(ui, message);
        ui.paragraph(left, TextRole::Dim, &text);
    }

    // The PCs on the network.
    let eyebrow = area.take_top(32.0);
    ui.label(
        eyebrow,
        TextRole::Eyebrow,
        Align::Start,
        ui.tr(TextId::PcsOnNetwork),
    );
    area.take_top(theme.gap);
    if model.connect.servers.is_empty() {
        let line = area.take_top(40.0);
        ui.label(
            line,
            TextRole::Body,
            Align::Start,
            ui.tr(TextId::StateSearching),
        );
        ui.paragraph(area, TextRole::Dim, ui.tr(TextId::NoPcsFound));
    } else {
        let fits = ((area.h + theme.gap) / (PC_PILL + theme.gap)).floor() as usize;
        let mut chosen = None;
        for (index, server) in model.connect.servers.iter().take(fits).enumerate() {
            let row = area.take_top(PC_PILL);
            area.take_top(theme.gap);
            let target = model.connect.target == Some(server.endpoints);
            let here = target && connected;
            let (status, tone) = if here {
                (ui.tr(TextId::PcConnectedShort), Some(theme.accent))
            } else if target {
                (status_state(ui, &view), Some(theme.text_dim))
            } else if server.protocol.is_none() {
                (ui.tr(TextId::ServerIncompatible), Some(theme.warning))
            } else if server.busy {
                (ui.tr(TextId::ServerBusyShort), Some(theme.warning))
            } else {
                (ui.tr(TextId::PcAvailable), None)
            };
            let address = server.endpoints.control.ip();
            let subtitle = match server.protocol {
                Some(version) => format!(
                    "{address} · {} {}.{}",
                    ui.tr(TextId::Protocol),
                    version.major,
                    version.minor
                ),
                None => address.to_string(),
            };
            let pill = Pill {
                title: &server.name,
                subtitle: Some(&subtitle),
                status,
                tone,
            };
            let enabled = server.protocol.is_some();
            let key = format!("pc_{index}");
            if ui.liquid_pill(&key, row, pill, here, enabled).clicked && !target {
                chosen = Some(ConnectRequest {
                    endpoints: server.endpoints,
                    server_id: Some(server.server_id),
                });
            }
        }
        actions.connect = actions.connect.or(chosen);
    }

    // Connect at startup, Manual IP, Connect or Disconnect.
    let toggle = bar.take_left(PC_TOGGLE.min(bar.w * 0.45));
    actions.autoconnect_changed |= ui
        .drop_toggle(
            "autoconnect",
            toggle,
            Some(ui.tr(TextId::AutoConnect)),
            &mut model.connect.autoconnect,
        )
        .changed;
    let has_main = model.connect.target.is_some() || model.connect.remembered.is_some();
    let main = has_main.then(|| {
        let rect = bar.take_right(PC_BUTTON);
        bar.take_right(theme.gap);
        rect
    });
    let manual = bar.take_right(PC_BUTTON);
    if ui
        .liquid_button("manual", manual, ui.tr(TextId::ManualIp), false)
        .clicked
    {
        model.connect.manual = Some(String::new());
        model.connect.manual_invalid = false;
    }
    if let Some(main) = main {
        if model.connect.target.is_some() {
            actions.disconnect |= ui
                .liquid_button("disconnect", main, ui.tr(TextId::Disconnect), false)
                .clicked;
        } else if let Some(remembered) = model.connect.remembered {
            if ui
                .liquid_button("reconnect", main, ui.tr(TextId::Connect), true)
                .clicked
            {
                actions.connect = Some(ConnectRequest {
                    endpoints: remembered,
                    server_id: model.connect.remembered_id,
                });
            }
        }
    }
}

/// The state in a word or two, for the core and the pill of a PC that is
/// not connected («Connecting…», «Not connected»). The header says it in
/// full and the note under the core says why.
fn status_state(ui: &Ui<'_>, view: &StatusView) -> &'static str {
    match (view.tone, view.title) {
        (Tone::Warning, _) => ui.tr(TextId::NotConnected),
        (Tone::Good, _) => ui.tr(TextId::PcConnectedShort),
        (Tone::Neutral, TextId::StateWaitingForStream) => ui.tr(TextId::PcConnectedShort),
        (Tone::Neutral, title) => ui.tr(title),
    }
}

// ------------------------------------------------------ Pulso (lens)

/// Pulso's cluster box and wave height.
const PULSO_CLUSTER: (f32, f32) = (470.0, 440.0);
const PULSO_WAVE: f32 = 280.0;
const PULSO_LINE: f32 = 32.0;

/// Where Pulso's pieces go in `rect`: the cluster, the wave, the p95 line
/// and the line with the video details.
fn pulso_layout(theme: &Theme, rect: Rect) -> (Rect, Rect, Rect, Rect) {
    let mut area = rect;
    let cluster = area.take_left(PULSO_CLUSTER.0);
    area.take_left(theme.gap * 2.0);
    let cluster = Rect::new(
        cluster.x,
        cluster.y + ((cluster.h - PULSO_CLUSTER.1) * 0.5).max(0.0),
        cluster.w,
        PULSO_CLUSTER.1.min(cluster.h),
    );
    let block = PULSO_WAVE + 6.0 + PULSO_LINE * 2.0;
    let top = area.y + ((area.h - block) * 0.5).max(0.0);
    let wave = Rect::new(area.x, top, area.w, PULSO_WAVE);
    let p95 = Rect::new(wave.x + 8.0, wave.bottom() + 6.0, wave.w - 8.0, PULSO_LINE);
    let details = Rect::new(p95.x, p95.bottom(), p95.w, PULSO_LINE);
    (cluster, wave, p95, details)
}

/// The figures of Pulso's drops: latency, frames, round trip, late.
fn pulso_figures(stats: &StatsView) -> [String; 4] {
    let dash = || "-".to_owned();
    [
        stats
            .latency_ms
            .map_or_else(dash, |(p50, _)| format!("{p50:.0}")),
        stats
            .frames_per_second
            .map_or_else(dash, |fps| format!("{fps:.0}")),
        stats
            .round_trip_ms
            .map_or_else(dash, |ms| format!("{ms:.1} ms")),
        stats.late_frames.to_string(),
    ]
}

/// The p95 line under the wave and the video details under it.
fn pulso_lines(ui: &Ui<'_>, model: &MenuModel) -> (String, String) {
    let stats = &model.stats;
    let window = ui.tr(TextId::LastFortyFiveSeconds);
    let p95 = match stats.latency_ms {
        Some((_, p95)) => format!("{window} · p95 {p95:.0} ms"),
        None => window.to_owned(),
    };
    let mut details = Vec::new();
    if let Some((width, height)) = stats.resolution {
        details.push(format!("{width} × {height}"));
    }
    if let Some(codec) = stats.codec {
        details.push(codec.to_owned());
    }
    if let MenuStatus::Connection(status) = &model.status {
        if let Some(version) = status.negotiated {
            details.push(format!(
                "{} {}.{}",
                ui.tr(TextId::Protocol),
                version.major,
                version.minor
            ));
        }
    }
    (p95, details.join(" · "))
}

/// [`stats_live_regions`] for Pulso in `rect`.
fn pulso_live_regions(
    theme: &Theme,
    rect: Rect,
    model: &MenuModel,
    before: &StatsView,
) -> Vec<Rect> {
    if model.stats.resolution.is_none() {
        return Vec::new();
    }
    let (cluster, wave, p95_line, details_line) = pulso_layout(theme, rect);
    let figures = snail_ui::drop_cluster_figures(theme, cluster, 3);
    let mut regions: Vec<Rect> = pulso_figures(&model.stats)
        .iter()
        .zip(pulso_figures(before).iter())
        .zip(figures)
        .filter(|((now, was), _)| now != was)
        .map(|(_, region)| region)
        .collect();
    regions.push(snail_ui::latency_wave_plot(wave));
    let lines_changed = |a: &StatsView, b: &StatsView| {
        let p95_text = |stats: &StatsView| stats.latency_ms.map(|(_, p95)| format!("{p95:.0}"));
        p95_text(a) != p95_text(b) || a.resolution != b.resolution || a.codec != b.codec
    };
    if lines_changed(&model.stats, before) {
        regions.push(p95_line);
        regions.push(details_line);
    }
    regions
}

/// The lens's Pulso screen (HUD-6): the cluster with the latency and its
/// satellites, the wave of the last 45 s with the p95 under it. Only the
/// wave and the figures change while it is open; see [`stats_live_regions`].
fn pulso_screen(ui: &mut Ui<'_>, rect: Rect, model: &MenuModel) {
    let theme = *ui.theme();
    if model.stats.resolution.is_none() {
        let mut area = rect.inset_xy(0.0, theme.gap * 2.0);
        let line = area.take_top(48.0);
        ui.label(
            line,
            TextRole::BodyStrong,
            Align::Start,
            ui.tr(TextId::NoVideoYet),
        );
        ui.paragraph(
            Rect::new(area.x, area.y, area.w.min(620.0), area.h),
            TextRole::Dim,
            ui.tr(TextId::PulseWaitsForVideo),
        );
        return;
    }
    let (cluster, wave, p95_line, details_line) = pulso_layout(&theme, rect);
    let [latency, frames, round_trip, late] = pulso_figures(&model.stats);
    ui.drop_cluster(
        cluster,
        ClusterDrop {
            value: &latency,
            caption: ui.tr(TextId::MsOfLatency),
        },
        &[
            ClusterDrop {
                value: &frames,
                caption: ui.tr(TextId::FramesPerSecondShort),
            },
            ClusterDrop {
                value: &round_trip,
                caption: ui.tr(TextId::RoundTripShort),
            },
            ClusterDrop {
                value: &late,
                caption: ui.tr(TextId::LateShort),
            },
        ],
    );
    let samples = model.latency_history.samples();
    ui.latency_wave(wave, &samples, LATENCY_WINDOW);
    let (p95, details) = pulso_lines(ui, model);
    ui.label(p95_line, TextRole::Dim, Align::Start, &p95);
    ui.label(details_line, TextRole::Dim, Align::Start, &details);
}

// ------------------------------------------------------------------ Stats

/// Height of a row of the Stats page, and of its «no video» line.
const STATS_ROW: f32 = 52.0;
const STATS_NO_VIDEO: f32 = 48.0;

fn stats_page(ui: &mut Ui<'_>, rect: Rect, model: &MenuModel) {
    let theme = *ui.theme();
    ui.card(rect);
    if model.stats.resolution.is_none() {
        let line = rect.inset(theme.padding).take_top(STATS_NO_VIDEO);
        ui.label(
            line,
            TextRole::BodyStrong,
            Align::Start,
            ui.tr(TextId::NoVideoYet),
        );
    }
    let rows = stats_rows(&model.stats, &model.status);
    for ((label, value), row) in rows
        .into_iter()
        .zip(stats_row_rects(&theme, rect, &model.stats))
    {
        ui.label(row, TextRole::Dim, Align::Start, ui.tr(label));
        ui.label(row, TextRole::Body, Align::End, &value);
    }
}

/// Rows of the Stats page in the card `rect`, under the «no video» line
/// when there is none.
fn stats_row_rects(theme: &Theme, rect: Rect, stats: &StatsView) -> [Rect; 7] {
    let mut inner = rect.inset(theme.padding);
    if stats.resolution.is_none() {
        inner.take_top(STATS_NO_VIDEO);
    }
    std::array::from_fn(|_| inner.take_top(STATS_ROW))
}

/// What changes on the open Stats page after a stats sample, when the
/// numbers go from `before` to the model's and the latency history got a
/// new sample. `None` when the page itself changes (video appeared or went
/// away) or is not shown, so the caller repaints everything.
///
/// - Lens (Pulso): the wave's plot, and the figures and lines whose text
///   changed. The liquid and the captions stay.
/// - Flat panel: the value cells whose text changed. The value is
///   right-aligned in the right half of its row.
pub(crate) fn stats_live_regions(
    theme: &Theme,
    bounds: Rect,
    model: &MenuModel,
    before: &StatsView,
) -> Option<Vec<Rect>> {
    let stats = &model.stats;
    if model.current_tab() != Tab::Stats
        || stats.resolution.is_some() != before.resolution.is_some()
    {
        return None;
    }
    let rect = page_area(theme, model.rocio, bounds);
    if model.rocio {
        return Some(pulso_live_regions(theme, rect, model, before));
    }
    let now = stats_rows(stats, &model.status);
    let was = stats_rows(before, &model.status);
    let rows = stats_row_rects(theme, rect, stats);
    Some(
        now.iter()
            .zip(&was)
            .zip(rows)
            .filter(|((now, was), _)| now.1 != was.1)
            .map(|(_, row)| Rect::new(row.center().x, row.y, row.w * 0.5, row.h))
            .collect(),
    )
}

/// Label and text of each row of the Stats page.
fn stats_rows(stats: &StatsView, status: &MenuStatus) -> [(TextId, String); 7] {
    let dash = || "—".to_owned();
    let protocol = match status {
        MenuStatus::Connection(status) => status
            .negotiated
            .map(|version| format!("{}.{}", version.major, version.minor)),
        _ => None,
    };
    [
        (
            TextId::VideoSize,
            stats
                .resolution
                .map_or_else(dash, |(width, height)| format!("{width} × {height}")),
        ),
        (TextId::Codec, stats.codec.map_or_else(dash, str::to_owned)),
        (
            TextId::FrameRate,
            stats
                .frames_per_second
                .map_or_else(dash, |fps| format!("{fps:.0}")),
        ),
        (
            TextId::Latency,
            stats.latency_ms.map_or_else(dash, |(p50, p95)| {
                format!("p50 {p50:.0} ms · p95 {p95:.0} ms")
            }),
        ),
        (TextId::LateFrames, stats.late_frames.to_string()),
        (
            TextId::RoundTrip,
            stats
                .round_trip_ms
                .map_or_else(dash, |ms| format!("{ms:.1} ms")),
        ),
        (TextId::Protocol, protocol.unwrap_or_else(dash)),
    ]
}

// ------------------------------------------------------------- Connection

fn connection_page(ui: &mut Ui<'_>, rect: Rect, status: &MenuStatus) {
    let theme = *ui.theme();
    let view = describe(status);
    ui.card(rect);
    let mut inner = rect.inset(theme.padding);
    let heading_rect = inner.take_top(40.0);
    ui.label(
        heading_rect,
        TextRole::Dim,
        Align::Start,
        ui.tr(TextId::TabConnection),
    );
    let title = inner.take_top(56.0);
    let color = tone_color(ui, view.tone);
    ui.label_colored(title, TextRole::Title, color, ui.tr(view.title));
    if let Some(server) = &view.server {
        let line = inner.take_top(40.0);
        ui.label(line, TextRole::Body, Align::Start, server);
    }
    if let Some((major, minor)) = view.protocol {
        let line = inner.take_top(36.0);
        let text = format!("{} {major}.{minor}", ui.tr(TextId::Protocol));
        ui.label(line, TextRole::Dim, Align::Start, &text);
    }
    if let MenuStatus::Connection(status) = status {
        if status.attempt > 0 {
            let line = inner.take_top(36.0);
            let text = format!("{} {}", ui.tr(TextId::Attempt), status.attempt);
            ui.label(line, TextRole::Dim, Align::Start, &text);
        }
    }
    if view.retrying {
        let line = inner.take_top(36.0);
        ui.label(
            line,
            TextRole::Dim,
            Align::Start,
            ui.tr(TextId::StateRetrying),
        );
    }
    if let Some((kind, message)) = &view.notice {
        inner.take_top(theme.gap * 2.0);
        let notice = inner.take_top(inner.h.min(112.0));
        let text = message_text(ui, message);
        ui.notice(notice, *kind, &text);
    }
}

// ---------------------------------------------------------------- General

/// Height of the appearance picker on the General page.
const PICKER: f32 = 124.0;
/// Width of the labels left of the watch selectors.
const WATCH_LABEL: f32 = 300.0;

fn general_page(ui: &mut Ui<'_>, rect: Rect, model: &mut MenuModel, actions: &mut ScreenActions) {
    let theme = *ui.theme();
    let mut inner = rect;

    // Language and the hold time of B, side by side.
    let mut top = inner.take_top(40.0 + CONTROL);
    let mut language = top.take_left(((top.w - theme.gap * 2.0) * 0.5).floor());
    top.take_left(theme.gap * 2.0);
    let label = language.take_top(40.0);
    ui.label(label, TextRole::Body, Align::Start, ui.tr(TextId::Language));
    let names = LANGUAGES.map(Language::native_name);
    actions.language_changed |= ui
        .segmented("language", language, &names, &mut model.language)
        .changed;
    let hold_text = format!("{:.1} s", model.hold_seconds);
    let slider_height = theme.row_height * 1.3;
    let slider = Rect::new(top.x, top.bottom() - slider_height, top.w, slider_height);
    actions.hold_changed |= ui
        .slider(
            "hold",
            slider,
            ui.tr(TextId::MenuHoldTime),
            &hold_text,
            &mut model.hold_seconds,
            MenuHold::MIN_SECONDS,
            MenuHold::MAX_SECONDS,
            0.5,
        )
        .changed;
    inner.take_top(theme.gap * 1.5);

    // Appearance (BUB-8): each one shown as its own liquid.
    let label = inner.take_top(36.0);
    ui.label(
        label,
        TextRole::Body,
        Align::Start,
        ui.tr(TextId::Appearance),
    );
    actions.appearance_changed |= ui
        .appearance_picker("appearance", inner.take_top(PICKER), &mut model.appearance)
        .changed;
    inner.take_top(theme.gap * 1.5);

    // The controller watch (BUB-7): when, on which hand, hour format.
    let rows: [(&str, TextId, Vec<&str>); 3] = [
        (
            "watch",
            TextId::WatchShow,
            vec![
                ui.tr(TextId::WatchOnLook),
                ui.tr(TextId::WatchAlways),
                ui.tr(TextId::WatchNever),
            ],
        ),
        (
            "watch_hand",
            TextId::WatchHand,
            vec![ui.tr(TextId::HandLeft), ui.tr(TextId::HandRight)],
        ),
        ("clock", TextId::ClockFormat, vec!["24 h", "12 h"]),
    ];
    for (key, title, options) in rows {
        let mut row = inner.take_top(CONTROL);
        inner.take_top(theme.gap);
        let label = row.take_left(WATCH_LABEL);
        ui.label(label, TextRole::Body, Align::Start, ui.tr(title));
        let selected = match key {
            "watch" => &mut model.watch_mode,
            "watch_hand" => &mut model.watch_hand,
            _ => &mut model.clock,
        };
        actions.watch_changed |= ui.segmented(key, row, &options, selected).changed;
    }

    // VR brightness (brightness plan) shares the bottom row with Close.
    let mut bottom = inner.take_bottom(theme.row_height * 1.3);
    let close = bottom.take_left(320.0_f32.min(bottom.w * 0.4));
    let close = Rect::new(close.x, close.bottom() - 60.0, close.w, 60.0);
    actions.close |= ui
        .primary_button("close-button", close, ui.tr(TextId::Close))
        .clicked;
    bottom.take_left(theme.gap * 2.0);
    let readout = format!("{:.0} %", model.brightness);
    actions.brightness_changed |= ui
        .slider(
            "brightness",
            bottom,
            ui.tr(TextId::VrBrightness),
            &readout,
            &mut model.brightness,
            Brightness::MIN_PERCENT,
            Brightness::MAX_PERCENT,
            Brightness::STEP_PERCENT,
        )
        .changed;
}

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;
    use std::time::Instant;

    use snail_openxr_client::DisplayRefresh;
    use snail_protocol::{ProtocolVersion, ProtocolWindow, SettingDescriptor};
    use snail_ui::{canvas_hash, Appearance, Panel, Point, PointerInput, Theme, SLIDER_READOUT};

    use super::*;
    use crate::discovery::DiscoveredServer;
    use crate::remote_settings::{RemoteSettings, RemoteSnapshot};
    use crate::settings::ServerEndpoints;

    fn connection(phase: ConnectionPhase) -> ConnectionStatus {
        ConnectionStatus {
            phase,
            server: Some("192.168.1.20:39451".parse::<SocketAddr>().unwrap()),
            attempt: 1,
            negotiated: None,
            compatibility_mode: false,
            issue: None,
        }
    }

    fn model(status: MenuStatus) -> MenuModel {
        MenuModel {
            status,
            ..MenuModel::default()
        }
    }

    fn tab_index(tab: Tab) -> usize {
        Tab::ALL.iter().position(|t| *t == tab).unwrap()
    }

    fn frame(panel: &mut Panel, model: &mut MenuModel, input: PointerInput) -> ScreenActions {
        let mut actions = ScreenActions::default();
        panel.frame(input, |ui| build(ui, model, &mut actions));
        actions
    }

    /// Press and release at `point`; returns the merged actions.
    fn click(panel: &mut Panel, model: &mut MenuModel, point: Point) -> ScreenActions {
        let mut merged = ScreenActions::default();
        for primary in [true, false] {
            let actions = frame(
                panel,
                model,
                PointerInput {
                    position: Some(point),
                    primary,
                    scroll: 0.0,
                },
            );
            merged.close |= actions.close;
            merged.language_changed |= actions.language_changed;
            merged.hold_changed |= actions.hold_changed;
            merged.appearance_changed |= actions.appearance_changed;
            merged.watch_changed |= actions.watch_changed;
            merged.motion_changed |= actions.motion_changed;
            merged.brightness_changed |= actions.brightness_changed;
            merged.connect = merged.connect.or(actions.connect);
            merged.disconnect |= actions.disconnect;
            merged.autoconnect_changed |= actions.autoconnect_changed;
            merged.refresh_hz = merged.refresh_hz.or(actions.refresh_hz);
            merged.optics_changed |= actions.optics_changed;
            merged.tab_changed |= actions.tab_changed;
            merged.desktop_source = merged.desktop_source.or(actions.desktop_source);
            merged.desktop_layout_changed |= actions.desktop_layout_changed;
            merged.desktop_recenter |= actions.desktop_recenter;
            merged.toggle_vr_desktop |= actions.toggle_vr_desktop;
            merged.toggle_keyboard |= actions.toggle_keyboard;
        }
        merged
    }

    /// Clicks over a grid inside `area` until `done` holds.
    fn click_until(
        panel: &mut Panel,
        model: &mut MenuModel,
        area: Rect,
        mut done: impl FnMut(&MenuModel, &ScreenActions) -> bool,
    ) -> ScreenActions {
        let mut y = area.y;
        while y < area.bottom() {
            let mut x = area.x;
            while x < area.right() {
                let actions = click(panel, model, Point::new(x, y));
                if done(model, &actions) {
                    return actions;
                }
                x += 24.0;
            }
            y += 12.0;
        }
        panic!("nothing in {area:?} did it");
    }

    // Content area of a 1280×800 panel with the default theme.
    const CONTENT: Rect = Rect {
        x: 24.0 + SIDEBAR + 24.0,
        y: 24.0 + HEADER + 24.0,
        w: 1280.0 - 48.0 - SIDEBAR - 24.0,
        h: 800.0 - 48.0 - HEADER - 24.0 - FOOTER - 12.0,
    };

    fn panel() -> Panel {
        Panel::new(1280, 800, Theme::default()).unwrap()
    }

    #[test]
    fn failing_connections_explain_why() {
        let mut status = connection(ConnectionPhase::Retrying);
        status.issue = Some(ConnectionIssue::ServerNotRunning);
        let view = describe(&MenuStatus::Connection(status.clone()));
        assert_eq!(view.title, TextId::StateCannotConnect);
        assert_eq!(view.tone, Tone::Warning);
        assert_eq!(
            view.notice,
            Some((
                ToastKind::Warning,
                Message::Text(TextId::IssueServerNotRunning)
            ))
        );
        assert_eq!(view.server.as_deref(), Some("192.168.1.20:39451"));
        assert!(view.retrying);
        status.phase = ConnectionPhase::Connecting;
        assert_eq!(
            describe(&MenuStatus::Connection(status.clone())).title,
            TextId::StateCannotConnect
        );
        status.issue = Some(ConnectionIssue::Other("odd failure".to_owned()));
        assert_eq!(
            describe(&MenuStatus::Connection(status)).notice,
            Some((ToastKind::Warning, Message::Raw("odd failure".to_owned())))
        );
    }

    #[test]
    fn established_sessions_show_protocol_and_compatibility() {
        let mut status = connection(ConnectionPhase::Streaming);
        status.negotiated = Some(ProtocolVersion { major: 0, minor: 5 });
        status.compatibility_mode = true;
        let view = describe(&MenuStatus::Connection(status));
        assert_eq!(
            (view.title, view.tone),
            (TextId::StateStreaming, Tone::Good)
        );
        assert_eq!(view.protocol, Some((0, 5)));
        assert_eq!(
            view.notice,
            Some((
                ToastKind::Warning,
                Message::Text(TextId::StateCompatibilityMode)
            ))
        );
        let idle = describe(&MenuStatus::Connection(ConnectionStatus {
            phase: ConnectionPhase::Idle,
            ..ConnectionStatus::default()
        }));
        assert_eq!(idle.title, TextId::NotConnected);
        assert_eq!(
            idle.notice,
            Some((ToastKind::Info, Message::Text(TextId::NoServerHint)))
        );
    }

    #[test]
    fn every_issue_has_a_translated_message() {
        let issues = [
            ConnectionIssue::ServerNotRunning,
            ConnectionIssue::ServerUnreachable,
            ConnectionIssue::ServerNotResponding,
            ConnectionIssue::ServerRejectedVersion {
                proposed: ProtocolVersion { major: 0, minor: 6 },
            },
            ConnectionIssue::ServerProtocolUnsupported {
                newest: ProtocolVersion { major: 0, minor: 4 },
                oldest: ProtocolVersion { major: 0, minor: 3 },
            },
            ConnectionIssue::IncompatibleServer,
            ConnectionIssue::ConnectionLost,
            ConnectionIssue::ServerClosedSession,
        ];
        for issue in issues {
            assert!(
                matches!(issue_message(&issue), Message::Text(_)),
                "{issue:?}"
            );
        }
    }

    fn discovered(name: &str, ip: &str, protocol: Option<ProtocolVersion>) -> DiscoveredServer {
        DiscoveredServer {
            name: name.to_owned(),
            server_id: [name.len() as u8; 16],
            endpoints: ServerEndpoints::with_default_ports(ip.parse().unwrap()),
            window: ProtocolWindow::current(),
            protocol,
            busy: false,
            last_seen: Instant::now(),
        }
    }

    /// Three PCs on the network (connected to the first, one too old), the
    /// numbers of a running stream and 45 s of latency with a short cut.
    fn with_session(model: &mut MenuModel) {
        let mut busy = discovered(
            "SALA-HTPC",
            "192.168.1.77",
            Some(ProtocolVersion::new(0, 7)),
        );
        busy.busy = true;
        model.connect.servers = vec![
            discovered(
                "DESKTOP-K7Q2M9X",
                "192.168.1.42",
                Some(ProtocolVersion::new(0, 7)),
            ),
            busy,
            discovered("PORTATIL", "192.168.1.80", None),
        ];
        model.connect.target = Some(model.connect.servers[0].endpoints);
        model.connect.remembered = model.connect.target;
        model.stats = StatsView {
            resolution: Some((3_648, 2_048)),
            codec: Some("HEVC"),
            frames_per_second: Some(72.0),
            latency_ms: Some((38.0, 52.0)),
            late_frames: 3,
            round_trip_ms: Some(4.2),
        };
        for index in 0..snail_ui::LATENCY_WINDOW {
            let t = index as f32;
            let sample =
                37.0 + (t * 0.3).sin() * 3.0 + if (30..35).contains(&index) { 14.0 } else { 0.0 };
            model
                .latency_history
                .push((!(60..64).contains(&index)).then_some(sample));
        }
    }

    fn streaming_with_settings() -> MenuModel {
        let mut status = connection(ConnectionPhase::Streaming);
        status.negotiated = Some(ProtocolVersion::new(0, 7));
        let mut model = model(MenuStatus::Connection(status));
        let u32_range = |minimum, maximum, step| SettingRange::U32 {
            minimum,
            maximum,
            step,
        };
        let entry = |id, value, range, apply| SettingDescriptor {
            id,
            value,
            range,
            apply,
        };
        model.remote.settings = RemoteSettings {
            available: true,
            snapshot: Some(RemoteSnapshot {
                revision: 1,
                settings: vec![
                    entry(
                        SettingId::BITRATE_KBPS,
                        SettingValue::U32(70_000),
                        u32_range(1_000, 100_000, 1_000),
                        SettingApply::Live,
                    ),
                    entry(
                        SettingId::RENDER_SCALE_PERCENT,
                        SettingValue::U32(100),
                        u32_range(50, 150, 5),
                        SettingApply::Live,
                    ),
                    entry(
                        SettingId::EYE_WIDTH,
                        SettingValue::U32(1_600),
                        u32_range(256, 2_560, 16),
                        SettingApply::RestartsStream,
                    ),
                    entry(
                        SettingId::EYE_HEIGHT,
                        SettingValue::U32(1_792),
                        u32_range(256, 2_560, 16),
                        SettingApply::RestartsStream,
                    ),
                    entry(
                        SettingId::REFRESH_HZ,
                        SettingValue::U32(90),
                        u32_range(60, 120, 1),
                        SettingApply::RestartsStream,
                    ),
                    entry(
                        SettingId::CODEC,
                        SettingValue::Enum(0),
                        SettingRange::Enum { options: 3 },
                        SettingApply::NextLaunch,
                    ),
                    entry(
                        SettingId::ABR,
                        SettingValue::Bool(true),
                        SettingRange::Bool,
                        SettingApply::Live,
                    ),
                    entry(
                        SettingId::AUTO_DRS,
                        SettingValue::Bool(false),
                        SettingRange::Bool,
                        SettingApply::Live,
                    ),
                    entry(
                        SettingId::RESAMPLE,
                        SettingValue::Enum(1),
                        SettingRange::Enum { options: 3 },
                        SettingApply::Live,
                    ),
                ],
            }),
            pending: None,
            last_result: None,
            streamers: Default::default(),
        };
        model
    }

    /// A v0.7 session showing desktop `showing` (or a VR app) with two monitors.
    fn desktop_session(showing: Option<u32>) -> MenuModel {
        let mut model = streaming_with_settings();
        let monitor = |id, name: &str, width, height| crate::desktop::DesktopMonitor {
            id,
            name: name.into(),
            width,
            height,
            refresh_millihz: 144_000,
        };
        model.desktop.view = crate::desktop::DesktopView {
            available: true,
            overlay_available: true,
            keyboard_available: false,
            monitors: vec![
                monitor(80, "DP-1", 1_920, 1_080),
                monitor(81, "HDMI-A-1", 2_560, 1_440),
            ],
            showing,
            revision: 3,
        };
        model
    }

    #[test]
    fn desktop_page_picks_monitors_and_shapes_the_screen() {
        let mut panel = panel();
        let mut model = desktop_session(Some(80));
        model.tab = tab_index(Tab::Desktop);
        // Monitors share the row: the second half is HDMI-A-1.
        let second = Point::new(
            CONTENT.x + CONTENT.w * 0.75,
            CONTENT.y + LABEL + CONTROL * 0.5,
        );
        let actions = click(&mut panel, &mut model, second);
        assert_eq!(actions.desktop_source, Some(81));
        // The curved toggle sits under the two sliders.
        let theme = Theme::default();
        let toggle_y = CONTENT.y
            + LABEL
            + CONTROL
            + theme.gap * 2.0
            + theme.row_height * 1.3 * 2.0
            + theme.row_height * 0.5;
        let toggle = Point::new(CONTENT.x + CONTENT.w - 40.0, toggle_y);
        let actions = click(&mut panel, &mut model, toggle);
        assert!(actions.desktop_layout_changed);
        assert!(!model.desktop.layout.curved);

        // Without DESKTOP_V1 nothing can be picked.
        let mut model = model_with_tab(MenuStatus::NotConfigured, Tab::Desktop);
        let actions = click(&mut panel, &mut model, second);
        assert_eq!(actions.desktop_source, None);
    }

    #[test]
    fn desktop_page_toggle_vr_desktop_button_fires_in_immersive_mode() {
        let mut panel = panel();
        let mut model = desktop_session(None);
        model.tab = tab_index(Tab::Desktop);
        let theme = Theme::default();
        // Bottom row: Recenter on left, ToggleVrDesktop on right.
        let row_y = CONTENT.y
            + LABEL
            + CONTROL
            + LABEL // DesktopVrRunning hint when showing.is_none()
            + theme.gap * 2.0
            + theme.row_height * 1.3 * 2.0
            + theme.row_height
            + theme.gap
            + CONTROL * 0.5;
        let overlay_btn = Point::new(CONTENT.x + CONTENT.w * 0.7, row_y);
        let actions = click(&mut panel, &mut model, overlay_btn);
        assert!(actions.toggle_vr_desktop);
        assert!(actions.close);

        // When overlay is unavailable, the button is absent.
        model.desktop.view.overlay_available = false;
        let actions = click(&mut panel, &mut model, overlay_btn);
        assert!(!actions.toggle_vr_desktop);
    }

    fn model_with_tab(status: MenuStatus, tab: Tab) -> MenuModel {
        let mut model = model(status);
        model.tab = tab_index(tab);
        model
    }

    #[test]
    fn every_tab_renders_in_both_languages() {
        let mut models = vec![
            model(MenuStatus::NotConfigured),
            model(MenuStatus::SettingsRejected),
            streaming_with_settings(),
        ];
        let mut idle = model(MenuStatus::Connection(ConnectionStatus {
            phase: ConnectionPhase::Idle,
            ..ConnectionStatus::default()
        }));
        idle.connect.servers = vec![
            discovered("desk", "192.168.1.20", Some(ProtocolVersion::new(0, 7))),
            discovered("old laptop", "192.168.1.30", None),
        ];
        idle.display_refresh = DisplayRefresh::new(72.0, &[72.0, 90.0, 120.0]);
        idle.stats.resolution = Some((1_600, 1_792));
        idle.stats.latency_ms = Some((38.0, 52.0));
        models.push(idle);
        models.push(desktop_session(Some(80)));
        models.push(desktop_session(None));
        for model in &mut models {
            for language in [0, 1] {
                model.language = language;
                let mut seen = Vec::new();
                // Brightness is a lens sub-tab: flat, it shows General.
                for tab in 0..Tab::SIDEBAR {
                    model.tab = tab;
                    let mut panel = panel();
                    panel.set_language(model.ui_language());
                    frame(&mut panel, model, PointerInput::default());
                    seen.push(canvas_hash(panel.canvas()));
                }
                seen.sort_unstable();
                seen.dedup();
                assert_eq!(seen.len(), Tab::SIDEBAR, "each tab looks different");
            }
        }
        // The manual IP page too.
        let mut manual = model(MenuStatus::NotConfigured);
        manual.connect.manual = Some("10.0.".to_owned());
        manual.connect.manual_invalid = true;
        frame(&mut panel(), &mut manual, PointerInput::default());
    }

    #[test]
    fn sidebar_switches_tabs() {
        let mut panel = panel();
        let mut model = model(MenuStatus::NotConfigured);
        let row = Theme::default().row_height;
        let stats = tab_index(Tab::Stats) as f32;
        let actions = click(
            &mut panel,
            &mut model,
            Point::new(24.0 + 60.0, CONTENT.y + row * stats + row * 0.4),
        );
        assert!(actions.tab_changed);
        assert_eq!(model.current_tab(), Tab::Stats);
    }

    #[test]
    fn clicking_a_discovered_pc_connects_to_it() {
        let mut panel = panel();
        let mut model = model(MenuStatus::NotConfigured);
        model.connect.servers = vec![
            discovered("old laptop", "192.168.1.30", None),
            discovered("desk", "192.168.1.20", Some(ProtocolVersion::new(0, 7))),
        ];
        // List below the 40 px title and a gap; rows with subtitles are
        // row_height + 12 px tall.
        let row = Theme::default().row_height + 12.0;
        let row_center = |index: f32| {
            Point::new(
                CONTENT.x + 200.0,
                CONTENT.y + 52.0 + row * index + row * 0.5,
            )
        };
        let incompatible = click(&mut panel, &mut model, row_center(0.0));
        assert_eq!(incompatible.connect, None, "no common protocol");
        let actions = click(&mut panel, &mut model, row_center(1.0));
        let request = actions.connect.unwrap();
        assert_eq!(request.endpoints, model.connect.servers[1].endpoints);
        assert_eq!(request.server_id, Some([4; 16]));
    }

    #[test]
    fn manual_ip_is_typed_on_the_keypad() {
        let mut panel = panel();
        let mut model = model(MenuStatus::NotConfigured);
        let right = Rect::new(
            CONTENT.x + CONTENT.w * 0.6,
            CONTENT.y,
            CONTENT.w * 0.4,
            CONTENT.h,
        );
        click_until(&mut panel, &mut model, right, |model, _| {
            model.connect.manual.is_some()
        });
        // Keypad on the right half: rows 1-2-3 / 4-5-6 / 7-8-9 / . 0 ⌫.
        let theme = Theme::default();
        let left_w = ((CONTENT.w - theme.padding) * 0.5).round();
        let keypad_x = CONTENT.x + left_w + theme.padding;
        let keypad_w = CONTENT.right() - keypad_x;
        let cell_w = (keypad_w - 2.0 * theme.gap) / 3.0;
        let cell_h = (KEYPAD - 3.0 * theme.gap) / 4.0;
        let key = |label: char| {
            let index = "123456789.0".find(label).unwrap();
            let (row, column) = (index / 3, index % 3);
            Point::new(
                keypad_x + (cell_w + theme.gap) * column as f32 + cell_w * 0.5,
                CONTENT.y + (cell_h + theme.gap) * row as f32 + cell_h * 0.5,
            )
        };
        // An invalid address is refused and explained.
        let connect = Point::new(CONTENT.x + left_w * 0.75, CONTENT.bottom() - CONTROL * 0.5);
        for label in "10.0".chars() {
            click(&mut panel, &mut model, key(label));
        }
        assert!(click(&mut panel, &mut model, connect).connect.is_none());
        assert!(model.connect.manual_invalid);
        for label in ".0.7".chars() {
            click(&mut panel, &mut model, key(label));
        }
        assert!(!model.connect.manual_invalid, "typing clears the warning");
        assert_eq!(model.connect.manual.as_deref(), Some("10.0.0.7"));
        let actions = click(&mut panel, &mut model, connect);
        assert_eq!(
            actions.connect.map(|request| request.endpoints),
            parse_manual_ip("10.0.0.7")
        );
        assert_eq!(model.connect.manual, None, "page closes after connecting");
    }

    #[test]
    fn stream_presets_and_switches_edit_the_pc_settings() {
        let mut panel = panel();
        let mut model = streaming_with_settings();
        model.tab = tab_index(Tab::Stream);
        assert_eq!(
            model.remote.preset(),
            None,
            "bilinear + CAS at 1600 → custom"
        );
        // "Low" is the first segment of the preset row.
        let low = Point::new(CONTENT.x + 60.0, CONTENT.y + LABEL + CONTROL * 0.5);
        click(&mut panel, &mut model, low);
        assert_eq!(model.remote.preset(), Some(0));
        assert_eq!(model.remote.u32(SettingId::EYE_WIDTH), Some(1_280));
        // ABR switch: left column, after the preset row and the sliders.
        let theme = Theme::default();
        let switches_y = CONTENT.y + LABEL + CONTROL + theme.gap + SLIDER + theme.gap;
        let abr = Point::new(CONTENT.x + 100.0, switches_y + theme.row_height * 0.5);
        click(&mut panel, &mut model, abr);
        assert_eq!(model.remote.bool(SettingId::ABR), Some(false));
        // Low changes width, height and bitrate (resample already matches).
        let edits = model.remote.take_edits();
        assert_eq!(edits.len(), 4, "{edits:?}");
    }

    #[test]
    fn stream_auto_drs_toggle_is_independent_and_visible_in_both_languages() {
        let mut panel = panel();
        let mut model = streaming_with_settings();
        model.tab = tab_index(Tab::Stream);
        if let Some(snapshot) = model.remote.settings.snapshot.as_mut() {
            snapshot.settings.extend([
                SettingDescriptor {
                    id: SettingId::DRS_MIN_PERCENT,
                    value: SettingValue::U32(70),
                    range: SettingRange::U32 {
                        minimum: 50,
                        maximum: 150,
                        step: 5,
                    },
                    apply: SettingApply::Live,
                },
                SettingDescriptor {
                    id: SettingId::DRS_MAX_PERCENT,
                    value: SettingValue::U32(100),
                    range: SettingRange::U32 {
                        minimum: 50,
                        maximum: 150,
                        step: 5,
                    },
                    apply: SettingApply::Live,
                },
            ]);
        }
        let theme = Theme::default();
        let switches_y = CONTENT.y + LABEL + CONTROL + theme.gap + SLIDER + theme.gap;
        let drs = Point::new(
            CONTENT.x + CONTENT.w * 0.75,
            switches_y + theme.row_height * 0.5,
        );

        for language in [0, 1] {
            model.language = language;
            panel.set_language(model.ui_language());
            assert_eq!(model.remote.bool(SettingId::AUTO_DRS), Some(false));
            frame(&mut panel, &mut model, PointerInput::default());
            let hash_off = canvas_hash(panel.canvas());

            // Toggle Auto-DRS ON.
            click(&mut panel, &mut model, drs);
            assert_eq!(model.remote.bool(SettingId::AUTO_DRS), Some(true));
            frame(&mut panel, &mut model, PointerInput::default());
            let hash_on = canvas_hash(panel.canvas());
            assert_ne!(
                hash_off, hash_on,
                "Auto-DRS warning/status must change visuals"
            );

            // Picking a Quality preset keeps Auto-DRS independent (still ON).
            let low = Point::new(CONTENT.x + 60.0, CONTENT.y + LABEL + CONTROL * 0.5);
            click(&mut panel, &mut model, low);
            assert_eq!(model.remote.preset(), Some(0));
            assert_eq!(model.remote.bool(SettingId::AUTO_DRS), Some(true));

            // Toggle Auto-DRS OFF again.
            click(&mut panel, &mut model, drs);
            assert_eq!(model.remote.bool(SettingId::AUTO_DRS), Some(false));
            let _ = model.remote.take_edits();
        }

        // Verify vertical budget with toast visible never overflows CONTENT.
        let total_height = (LABEL + CONTROL + theme.gap)
            + (SLIDER + theme.gap)
            + (theme.row_height + theme.gap)
            + 2.0 * (LABEL + CONTROL + theme.gap)
            + LABEL
            + 56.0;
        assert!(
            total_height <= CONTENT.h,
            "stream page overflows CONTENT ({total_height} > {})",
            CONTENT.h
        );
    }

    #[test]
    fn audio_page_renders_and_toggles_audio_and_microphone_settings_without_overflow() {
        let mut panel = panel();
        let mut model = streaming_with_settings();
        model.tab = tab_index(Tab::Audio);
        if let Some(snapshot) = model.remote.settings.snapshot.as_mut() {
            snapshot.settings.extend([
                SettingDescriptor {
                    id: SettingId::AUDIO_ENABLED,
                    value: SettingValue::Bool(true),
                    range: SettingRange::Bool,
                    apply: SettingApply::Live,
                },
                SettingDescriptor {
                    id: SettingId::AUDIO_VOLUME_PERCENT,
                    value: SettingValue::U32(100),
                    range: SettingRange::U32 {
                        minimum: 0,
                        maximum: 150,
                        step: 5,
                    },
                    apply: SettingApply::Live,
                },
                SettingDescriptor {
                    id: SettingId::MIC_ENABLED,
                    value: SettingValue::Bool(true),
                    range: SettingRange::Bool,
                    apply: SettingApply::Live,
                },
                SettingDescriptor {
                    id: SettingId::MIC_GAIN_PERCENT,
                    value: SettingValue::U32(100),
                    range: SettingRange::U32 {
                        minimum: 0,
                        maximum: 200,
                        step: 5,
                    },
                    apply: SettingApply::Live,
                },
            ]);
        }
        frame(&mut panel, &mut model, PointerInput::default());
        let theme = Theme::default();
        let audio_toggle = Point::new(CONTENT.x + 120.0, CONTENT.y + theme.row_height * 0.5);
        click(&mut panel, &mut model, audio_toggle);
        assert_eq!(model.remote.bool(SettingId::AUDIO_ENABLED), Some(false));

        let mic_toggle = Point::new(
            CONTENT.x + CONTENT.w * 0.75,
            CONTENT.y + theme.row_height * 0.5,
        );
        click(&mut panel, &mut model, mic_toggle);
        assert_eq!(model.remote.bool(SettingId::MIC_ENABLED), Some(false));

        // Sliders sit well inside CONTENT bounds (no vertical clipping).
        let slider_y = CONTENT.y + theme.row_height + theme.gap * 2.0 + SLIDER * 0.7;
        assert!(slider_y < CONTENT.bottom() - 100.0);
        let vol_slider_low = Point::new(CONTENT.x + 20.0, slider_y);
        click(&mut panel, &mut model, vol_slider_low);
        assert!(
            model
                .remote
                .u32(SettingId::AUDIO_VOLUME_PERCENT)
                .is_some_and(|v| v < 100),
            "volume slider must be interactive inside CONTENT"
        );
    }

    #[test]
    fn display_page_edits_the_desktop_video_settings() {
        let mut panel = panel();
        let mut model = streaming_with_settings();
        model.tab = tab_index(Tab::Display);
        model.display_refresh = DisplayRefresh::new(72.0, &[72.0, 90.0, 120.0]);
        if let Some(snapshot) = model.remote.settings.snapshot.as_mut() {
            snapshot.settings.extend([
                SettingDescriptor {
                    id: SettingId::DESKTOP_RESOLUTION,
                    value: SettingValue::Enum(0),
                    range: SettingRange::Enum { options: 4 },
                    apply: SettingApply::Live,
                },
                SettingDescriptor {
                    id: SettingId::DESKTOP_BITRATE_KBPS,
                    value: SettingValue::U32(20_000),
                    range: SettingRange::U32 {
                        minimum: 2_000,
                        maximum: 50_000,
                        step: 1_000,
                    },
                    apply: SettingApply::Live,
                },
            ]);
        }
        frame(&mut panel, &mut model, PointerInput::default());
        if let Ok(path) = std::env::var("SNAILXR_MENU_PPM") {
            let canvas = panel.canvas();
            let bounds = canvas.bounds();
            let (w, h) = (bounds.w as usize, bounds.h as usize);
            let mut ppm = format!("P6 {w} {h} 255\n").into_bytes();
            for pixel in canvas.pixels() {
                ppm.extend_from_slice(&pixel[..3]);
            }
            std::fs::write(path, ppm).unwrap();
        }
        // Rows: refresh, optics, then the desktop video section.
        let theme = Theme::default();
        let section_top = CONTENT.y + (LABEL + CONTROL + theme.gap * 2.0) * 2.0;
        let seven_twenty = Point::new(
            CONTENT.x + CONTENT.w * 0.625,
            section_top + LABEL * 2.0 + CONTROL * 0.5,
        );
        assert!(seven_twenty.y < CONTENT.bottom());
        click(&mut panel, &mut model, seven_twenty);
        assert_eq!(model.remote.choice(SettingId::DESKTOP_RESOLUTION), Some(2));
        let slider_y = section_top + LABEL * 2.0 + CONTROL + theme.gap + SLIDER * 0.7;
        assert!(slider_y < CONTENT.bottom(), "the bitrate slider fits");
        click(
            &mut panel,
            &mut model,
            Point::new(CONTENT.x + 20.0, slider_y),
        );
        assert!(model
            .remote
            .u32(SettingId::DESKTOP_BITRATE_KBPS)
            .is_some_and(|kbps| kbps < 20_000));
        // Even with the taller RefreshUnavailable notice (64 px instead of CONTROL),
        // the desktop video section + hint must still fit inside CONTENT.
        let unavailable_bottom = CONTENT.y
            + (LABEL + 64.0 + theme.gap * 2.0)
            + (LABEL + CONTROL + theme.gap * 2.0)
            + (LABEL * 2.0 + CONTROL + theme.gap + SLIDER + LABEL);
        assert!(
            unavailable_bottom <= CONTENT.bottom(),
            "desktop video section overflows with RefreshUnavailable ({unavailable_bottom} > {})",
            CONTENT.bottom()
        );
    }

    #[test]
    fn display_page_requests_a_refresh_rate() {
        let mut panel = panel();
        let mut model = model(MenuStatus::NotConfigured);
        model.tab = tab_index(Tab::Display);
        model.display_refresh = DisplayRefresh::new(72.0, &[72.0, 90.0, 120.0]);
        let ninety = Point::new(
            CONTENT.x + CONTENT.w * 0.5,
            CONTENT.y + LABEL + CONTROL * 0.5,
        );
        let actions = click(&mut panel, &mut model, ninety);
        assert_eq!(actions.refresh_hz, Some(90.0));
        assert_eq!(model.display_refresh.current_hz, 90.0);
    }

    #[test]
    fn close_button_and_language_still_work() {
        let mut panel = panel();
        let mut model = model(MenuStatus::NotConfigured);
        let actions = click(
            &mut panel,
            &mut model,
            Point::new(1280.0 - 24.0 - 32.0, 24.0 + 32.0),
        );
        assert!(actions.close);
        model.tab = tab_index(Tab::General);
        frame(&mut panel, &mut model, PointerInput::default());
        let english = canvas_hash(panel.canvas());
        let half = ((CONTENT.w - 24.0) * 0.5).floor();
        let espanol = Point::new(CONTENT.x + half * 0.75, CONTENT.y + 40.0 + CONTROL * 0.5);
        let actions = click(&mut panel, &mut model, espanol);
        assert!(actions.language_changed);
        assert_eq!(model.ui_language(), Language::Spanish);
        panel.set_language(model.ui_language());
        frame(&mut panel, &mut model, PointerInput::default());
        assert_ne!(canvas_hash(panel.canvas()), english);
    }

    /// Page area of the General screen on the «Rocío» lens.
    /// Lens model on `tab`, connected and streaming from a PC with a long
    /// discovered name.
    fn lens_model(tab: Tab) -> MenuModel {
        let mut model = model(MenuStatus::Connection(connection(
            ConnectionPhase::Streaming,
        )));
        model.rocio = true;
        model.tab = tab_index(tab);
        model
    }

    #[test]
    fn lens_header_has_no_recenter_and_still_closes() {
        let header = Rect::new(
            LENS_PX.x + 24.0,
            LENS_PX.y + 24.0,
            LENS_PX.w - 48.0,
            LENS_HEADER,
        );
        for tab in [Tab::Stream, Tab::General] {
            let mut panel = panel();
            let mut model = lens_model(tab);
            let mut x = header.x + 4.0;
            while x < header.right() - LENS_CLOSE - 4.0 {
                for y in [header.y + 20.0, header.center().y, header.bottom() - 12.0] {
                    let actions = click(&mut panel, &mut model, Point::new(x, y));
                    assert!(!actions.desktop_recenter, "{tab:?} at {x},{y}");
                    assert!(!actions.close, "{tab:?} at {x},{y}");
                }
                x += 24.0;
            }
            let close = Point::new(header.right() - LENS_CLOSE * 0.5, header.center().y);
            assert!(click(&mut panel, &mut model, close).close, "{tab:?}");
        }
    }

    #[test]
    fn lens_header_switches_sub_tabs() {
        let mut panel = panel();
        let mut model = lens_model(Tab::Stream);
        let header = LENS_PX.inset(24.0);
        let tabs_right = header.right() - LENS_CLOSE - 24.0;
        let display = Point::new(
            tabs_right - LENS_TABS_W * 0.25,
            header.y + LENS_HEADER * 0.5,
        );
        let actions = click(&mut panel, &mut model, display);
        assert!(actions.tab_changed);
        assert_eq!(model.current_tab(), Tab::Display);

        // The page fades and the tab's liquid flows (HUD-9), then both
        // land on what a lens opened on Display shows.
        assert!(panel.animating());
        let mut t = 0.0;
        while panel.animating() {
            t += 1.0 / 72.0;
            assert!(t < 0.5, "still moving at {t} s");
            panel.set_time(t);
            frame(&mut panel, &mut model, PointerInput::default());
        }
        let mut fresh = super::tests::panel();
        let mut opened = lens_model(Tab::Display);
        frame(&mut fresh, &mut opened, PointerInput::default());
        assert_eq!(canvas_hash(panel.canvas()), canvas_hash(fresh.canvas()));
    }

    #[test]
    fn lens_header_texts_fit_in_every_appearance_and_language() {
        use super::super::rocio::Bubble;
        let inner = LENS_PX.w - 48.0 - LENS_CLOSE - 24.0;
        let with_tabs = inner - LENS_TABS_W - 24.0;
        // A long PC name, as Windows hostnames go.
        let pc = "DESKTOP-K7Q2M9X";
        let states = [
            TextId::NotConnected,
            TextId::StateConnecting,
            TextId::StateCannotConnect,
            TextId::StateSyncingClock,
            TextId::StateWaitingShort,
            TextId::StateStreaming,
            TextId::StateStopped,
        ];
        for appearance in snail_ui::Appearance::ALL {
            let mut fonts = snail_ui::Fonts::with_set(appearance.font_category().set()).unwrap();
            let theme = appearance.theme();
            let title = theme.text_style(TextRole::Title);
            let small = theme.text_style(TextRole::Small);
            for language in Language::ALL {
                for bubble in Bubble::ALL {
                    let room = if bubble.tabs().len() > 1 {
                        with_tabs
                    } else {
                        inner
                    };
                    let text = bubble.label().text(language);
                    let width = fonts.measure(title, text);
                    assert!(width <= room, "{text} in {appearance:?}: {width}");
                    let bold = theme.text_style(TextRole::BodyStrong);
                    let cell = LENS_TABS_W / 2.0 - 8.0 - 12.0;
                    for tab in bubble.tabs().iter().filter(|_| bubble.tabs().len() > 1) {
                        let text = tab.label().text(language);
                        let width = fonts.measure(bold, text);
                        assert!(width <= cell, "{text} in {appearance:?}: {width}");
                    }
                }
                for state in states {
                    let text = format!("{} · {pc}", state.text(language));
                    // Dot and its gap (`Ui::status_line`).
                    let width = fonts.measure(small, &text) + 20.0;
                    assert!(width <= with_tabs, "{text} in {appearance:?}: {width}");
                }
            }
        }
    }

    fn lens_page() -> Rect {
        let mut area = LENS_PX.inset(24.0);
        area.take_top(LENS_HEADER + 12.0);
        area
    }

    #[test]
    fn settings_screen_picks_appearance_language_hold_watch_and_motion() {
        let mut panel = panel();
        let mut model = MenuModel {
            rocio: true,
            tab: tab_index(Tab::General),
            ..model(MenuStatus::NotConfigured)
        };
        assert_eq!(model.watch(), crate::settings::WatchSettings::default());
        frame(&mut panel, &mut model, PointerInput::default());
        let page = lens_page();

        // The third drop, on its name.
        let drops_top = page.y + SECTION_HEAD;
        let cell = page.w / 4.0;
        let cream = Point::new(page.x + cell * 2.5, drops_top + APPEARANCE_DROPS - 16.0);
        let actions = click(&mut panel, &mut model, cream);
        assert!(actions.appearance_changed);
        assert_eq!(model.appearance(), snail_ui::Appearance::CreamBubbles);

        let rows_top = drops_top + APPEARANCE_DROPS + 12.0 + RULE + 12.0;
        assert!(rows_top + FIELD_ROW * 5.0 <= page.bottom());
        let row = |index: f32| rows_top + FIELD_ROW * (index + 0.5);
        let control = page.right() - SETTINGS_CONTROL;
        let option = |x: f32, width: f32, count: f32, index: f32| {
            x + 4.0 + (width - 8.0) / count * (index + 0.5)
        };
        let point = |x: f32, index: f32| Point::new(x, row(index));

        let español = option(control, SETTINGS_CONTROL, 2.0, 1.0);
        let actions = click(&mut panel, &mut model, point(español, 0.0));
        assert!(actions.language_changed);
        assert_eq!(model.ui_language(), Language::Spanish);

        // The far end of the hold slider's track.
        let track_end = page.right() - SLIDER_READOUT - 12.0 - 22.0;
        let actions = click(&mut panel, &mut model, point(track_end, 1.0));
        assert!(actions.hold_changed);
        assert_eq!(model.hold_seconds, MenuHold::MAX_SECONDS);

        let always = option(control, SETTINGS_CONTROL, 3.0, 1.0);
        let actions = click(&mut panel, &mut model, point(always, 2.0));
        assert!(actions.watch_changed);
        let hand_w = SETTINGS_CONTROL - CLOCK_FORMAT_W - 12.0;
        let left = option(control, hand_w, 2.0, 0.0);
        click(&mut panel, &mut model, point(left, 3.0));
        let h12 = option(page.right() - CLOCK_FORMAT_W, CLOCK_FORMAT_W, 2.0, 1.0);
        click(&mut panel, &mut model, point(h12, 3.0));
        assert_eq!(
            model.watch(),
            crate::settings::WatchSettings {
                mode: crate::settings::WatchMode::Always,
                hand: crate::settings::WatchHand::Left,
                clock: crate::settings::ClockFormat::H12,
            }
        );

        let actions = click(&mut panel, &mut model, point(control + 40.0, 4.0));
        assert!(actions.motion_changed);
        assert!(model.reduce_motion);
        // The lens has its own close in the header: no button on the page.
        let actions = click(&mut panel, &mut model, point(page.x + 40.0, 4.0));
        assert!(!actions.close && !actions.motion_changed);
    }

    #[test]
    fn controller_safeguards_row_shows_only_when_the_pc_has_the_setting_and_toggles_it() {
        let mut panel = panel();
        let mut model = MenuModel {
            rocio: true,
            tab: tab_index(Tab::General),
            ..streaming_with_settings()
        };
        assert_eq!(model.remote.bool(SettingId::CONTROLLER_SAFEGUARDS), None);
        frame(&mut panel, &mut model, PointerInput::default());
        let page = lens_page();
        let rows_top = page.y + SECTION_HEAD + APPEARANCE_DROPS + 12.0 + RULE + 12.0;
        let control = page.right() - SETTINGS_CONTROL;

        // Without the setting the five rows keep the layout they always had:
        // a click where the sixth row would be does nothing.
        let sixth = Point::new(page.right() - 100.0, rows_top + FIELD_ROW * 5.5);
        click(&mut panel, &mut model, sixth);
        assert_eq!(model.remote.bool(SettingId::CONTROLLER_SAFEGUARDS), None);

        model
            .remote
            .settings
            .snapshot
            .as_mut()
            .expect("snapshot")
            .settings
            .push(SettingDescriptor {
                id: SettingId::CONTROLLER_SAFEGUARDS,
                value: SettingValue::Bool(false),
                range: SettingRange::Bool,
                apply: SettingApply::Live,
            });
        frame(&mut panel, &mut model, PointerInput::default());
        assert_eq!(
            model.remote.bool(SettingId::CONTROLLER_SAFEGUARDS),
            Some(false)
        );
        // Six rows share the page, so each is shorter than FIELD_ROW and the
        // last one still ends inside the page.
        let rows_h = page.bottom() - rows_top;
        let row_h = (rows_h / 6.0).min(FIELD_ROW);
        assert!((CONTROL..FIELD_ROW).contains(&row_h));
        let toggle = Point::new(page.right() - 100.0, rows_top + row_h * 5.5);
        click(&mut panel, &mut model, toggle);
        assert_eq!(
            model.remote.bool(SettingId::CONTROLLER_SAFEGUARDS),
            Some(true)
        );
        click(&mut panel, &mut model, toggle);
        assert_eq!(
            model.remote.bool(SettingId::CONTROLLER_SAFEGUARDS),
            Some(false)
        );
        // The reduce-motion row above it is still where it is.
        let actions = click(
            &mut panel,
            &mut model,
            Point::new(control + 40.0, rows_top + row_h * 4.5),
        );
        assert!(actions.motion_changed);
    }

    #[test]
    fn brightness_sub_tab_drags_in_steps_and_resets() {
        use super::super::rocio::Bubble;
        assert_eq!(Bubble::Settings.tabs(), &[Tab::General, Tab::Brightness]);
        assert_eq!(Bubble::of_tab(Tab::Brightness), Bubble::Settings);
        let mut panel = panel();
        let mut model = MenuModel {
            rocio: true,
            tab: tab_index(Tab::Brightness),
            ..model(MenuStatus::NotConfigured)
        };
        assert_eq!(model.brightness, 100.0);
        frame(&mut panel, &mut model, PointerInput::default());
        let page = lens_page();
        let slider = page.y + FIELD_ROW * 0.5;
        let control = page.right() - SETTINGS_CONTROL;

        // The start of the track is the minimum, 20 %.
        let actions = click(&mut panel, &mut model, Point::new(control + 2.0, slider));
        assert!(actions.brightness_changed);
        assert_eq!(model.brightness, 20.0);
        // Somewhere in the middle: always a multiple of 5.
        let middle = control + (SETTINGS_CONTROL - SLIDER_READOUT) * 0.45;
        let actions = click(&mut panel, &mut model, Point::new(middle, slider));
        assert!(actions.brightness_changed);
        assert!(model.brightness > 20.0 && model.brightness < 100.0);
        assert_eq!(model.brightness % 5.0, 0.0, "{}", model.brightness);
        assert_eq!(model.brightness().percent(), model.brightness);

        // Reset brings it back to 100 %; at 100 % it changes nothing.
        let reset = Point::new(
            page.right() - BRIGHTNESS_RESET_W * 0.5,
            page.y + FIELD_ROW + 12.0 + CONTROL * 0.5,
        );
        let actions = click(&mut panel, &mut model, reset);
        assert!(actions.brightness_changed);
        assert_eq!(model.brightness, 100.0);
        let actions = click(&mut panel, &mut model, reset);
        assert!(!actions.brightness_changed);
    }

    #[test]
    fn flat_panel_shows_brightness_on_general() {
        let render = |tab| {
            let mut panel = panel();
            let mut model = MenuModel {
                tab: tab_index(tab),
                ..model(MenuStatus::NotConfigured)
            };
            frame(&mut panel, &mut model, PointerInput::default());
            canvas_hash(panel.canvas())
        };
        assert_eq!(render(Tab::Brightness), render(Tab::General));

        let mut panel = panel();
        let mut model = MenuModel {
            tab: tab_index(Tab::General),
            ..model(MenuStatus::NotConfigured)
        };
        let theme = *panel.theme();
        let mut area = page_area(&theme, false, panel.canvas().bounds());
        let mut bottom = area.take_bottom(theme.row_height * 1.3);
        let _close = bottom.take_left(320.0_f32.min(bottom.w * 0.4));
        bottom.take_left(theme.gap * 2.0);
        let actions = click(
            &mut panel,
            &mut model,
            Point::new(bottom.x + 20.0, bottom.center().y),
        );
        assert!(actions.brightness_changed);
        assert_eq!(model.brightness, 20.0);
    }

    #[test]
    fn settings_texts_fit_in_every_appearance_and_language() {
        let page = lens_page();
        let label = page.w - SETTINGS_CONTROL - 24.0;
        let cell = |width: f32, count: f32| (width - 8.0) / count - 24.0;
        let hand_w = SETTINGS_CONTROL - CLOCK_FORMAT_W - 12.0;
        for appearance in snail_ui::Appearance::ALL {
            let mut fonts = snail_ui::Fonts::with_set(appearance.font_category().set()).unwrap();
            let theme = appearance.theme();
            let body = theme.text_style(TextRole::Body);
            let strong = theme.text_style(TextRole::BodyStrong);
            let dim = theme.text_style(TextRole::Dim);
            let eyebrow = theme.text_style(TextRole::Eyebrow);
            for language in Language::ALL {
                let tr = |id: TextId| id.text(language);
                let mut fits = |style, text: &str, room: f32| {
                    let width = fonts.measure(style, text);
                    assert!(width <= room, "{text} in {appearance:?}: {width} > {room}");
                    width
                };
                let version = format!("{} {}", tr(TextId::Version), env!("CARGO_PKG_VERSION"));
                let used = fits(eyebrow, tr(TextId::Appearance), page.w);
                fits(dim, &version, page.w - used - 24.0);
                for name in snail_ui::Appearance::ALL.map(|a| a.name()) {
                    fits(strong, name, page.w / 4.0 - 12.0);
                }
                for title in [
                    TextId::Language,
                    TextId::MenuHoldTime,
                    TextId::WatchShow,
                    TextId::WatchHandAndFormat,
                    TextId::ReduceMotion,
                    TextId::VrBrightness,
                ] {
                    fits(body, tr(title), label);
                }
                let room = page.w - SAFEGUARDS_CONTROL - 24.0;
                fits(body, tr(TextId::ControllerSafeguards), room);
                fits(dim, tr(TextId::ControllerSafeguardsHelp), room);
                for help in [
                    TextId::HoldBToToggle,
                    TextId::ReduceMotionHelp,
                    TextId::VrBrightnessHelp,
                ] {
                    fits(dim, tr(help), label);
                }
                fits(
                    strong,
                    tr(TextId::ResetBrightness),
                    BRIGHTNESS_RESET_W - 48.0,
                );
                for tab in [TextId::TabGeneral, TextId::TabBrightness] {
                    fits(strong, tr(tab), cell(LENS_TABS_W, 2.0));
                }
                for name in LANGUAGES.map(Language::native_name) {
                    fits(strong, name, cell(SETTINGS_CONTROL, 2.0));
                }
                for show in [TextId::WatchOnLook, TextId::WatchAlways, TextId::WatchNever] {
                    fits(strong, tr(show), cell(SETTINGS_CONTROL, 3.0));
                }
                for hand in [TextId::HandLeft, TextId::HandRight] {
                    fits(strong, tr(hand), cell(hand_w, 2.0));
                }
                for format in ["24 h", "12 h"] {
                    fits(strong, format, cell(CLOCK_FORMAT_W, 2.0));
                }
                let metrics = fonts.line_metrics(dim);
                let line_height = (metrics.ascent - metrics.descent + metrics.line_gap).ceil();
                let lines = fonts
                    .wrap(dim, tr(TextId::BrightnessKeepsMenu), page.w)
                    .len();
                assert!(
                    lines as f32 * line_height <= FIELD_ROW,
                    "BrightnessKeepsMenu wrapped to {lines} lines ({} px > {FIELD_ROW})",
                    lines as f32 * line_height
                );
            }
        }
    }

    /// With `SNAIL_ROCIO_PREVIEW=dir`, writes the Settings lens and its
    /// Brightness sub-tab in every appearance and language
    /// (`settings_<appearance>_<lang>.ppm`, `brightness_…`).
    #[test]
    fn settings_preview_in_every_appearance() {
        let Some(dir) = std::env::var_os("SNAIL_ROCIO_PREVIEW") else {
            return;
        };
        std::fs::create_dir_all(&dir).unwrap();
        for (index, appearance) in snail_ui::Appearance::ALL.into_iter().enumerate() {
            for (language, code) in [(0, "en"), (1, "es")] {
                for (tab, name) in [(Tab::General, "settings"), (Tab::Brightness, "brightness")] {
                    let mut panel = Panel::with_appearance(1280, 800, appearance).unwrap();
                    let mut model = MenuModel {
                        rocio: true,
                        tab: tab_index(tab),
                        appearance: index,
                        language,
                        brightness: 60.0,
                        ..model(MenuStatus::NotConfigured)
                    };
                    panel.set_language(model.ui_language());
                    frame(&mut panel, &mut model, PointerInput::default());
                    let path = std::path::Path::new(&dir)
                        .join(format!("{name}_{}_{code}.ppm", appearance.key()));
                    std::fs::write(
                        path,
                        snail_ui::encode_ppm(panel.canvas(), Color::hex(0x2B3036)),
                    )
                    .unwrap();
                }
            }
        }
    }

    /// With `SNAIL_ROCIO_PREVIEW=dir`, writes the lens of every drop while
    /// streaming, in every appearance and language
    /// (`lens_<tab>_<appearance>_<lang>.ppm`): the header shows its status
    /// sentence and, on Imagen, its sub-tabs.
    #[test]
    fn lens_preview_in_every_appearance() {
        let Some(dir) = std::env::var_os("SNAIL_ROCIO_PREVIEW") else {
            return;
        };
        std::fs::create_dir_all(&dir).unwrap();
        for (index, appearance) in snail_ui::Appearance::ALL.into_iter().enumerate() {
            for (language, code) in [(0, "en"), (1, "es")] {
                for tab in [
                    Tab::Connect,
                    Tab::Stream,
                    Tab::Display,
                    Tab::Audio,
                    Tab::Stats,
                ] {
                    let mut panel = Panel::with_appearance(1280, 800, appearance).unwrap();
                    let mut model = MenuModel {
                        rocio: true,
                        tab: tab_index(tab),
                        appearance: index,
                        language,
                        ..imagen_lens(tab)
                    };
                    with_session(&mut model);
                    panel.set_language(model.ui_language());
                    frame(&mut panel, &mut model, PointerInput::default());
                    let name = format!("lens_{tab:?}_{}_{code}.ppm", appearance.key());
                    std::fs::write(
                        std::path::Path::new(&dir).join(name.to_lowercase()),
                        snail_ui::encode_ppm(panel.canvas(), Color::hex(0x2B3036)),
                    )
                    .unwrap();
                }
                // The PC screen while the PC does not answer.
                let mut panel = Panel::with_appearance(1280, 800, appearance).unwrap();
                let mut status = connection(ConnectionPhase::Retrying);
                status.attempt = 3;
                status.issue = Some(ConnectionIssue::ServerUnreachable);
                let mut model = MenuModel {
                    rocio: true,
                    tab: tab_index(Tab::Connect),
                    appearance: index,
                    language,
                    ..model(MenuStatus::Connection(status))
                };
                with_session(&mut model);
                model.stats = StatsView::default();
                panel.set_language(model.ui_language());
                frame(&mut panel, &mut model, PointerInput::default());
                let name = format!("lens_pc_offline_{}_{code}.ppm", appearance.key());
                std::fs::write(
                    std::path::Path::new(&dir).join(name),
                    snail_ui::encode_ppm(panel.canvas(), Color::hex(0x2B3036)),
                )
                .unwrap();
            }
        }
    }

    fn streaming_stats(latency: f32, frames: f32) -> StatsView {
        StatsView {
            resolution: Some((1_600, 1_792)),
            codec: Some("HEVC"),
            frames_per_second: Some(frames),
            latency_ms: Some((latency, 52.0)),
            late_frames: 0,
            round_trip_ms: Some(4.2),
        }
    }

    #[test]
    fn stats_regions_repaint_only_what_changed_and_match_a_full_repaint() {
        for rocio in [false, true] {
            let mut model = lens_model(Tab::Stats);
            model.rocio = rocio;
            model.stats = streaming_stats(38.0, 72.0);
            for index in 0..30 {
                model.latency_history.push(Some(36.0 + (index % 5) as f32));
            }
            let mut live = Panel::with_appearance(1280, 800, Appearance::CreamBubbles).unwrap();
            frame(&mut live, &mut model, PointerInput::default());
            let before = std::mem::replace(&mut model.stats, streaming_stats(41.0, 72.0));
            let bounds = live.canvas().bounds();
            let regions = stats_live_regions(live.theme(), bounds, &model, &before).unwrap();
            // Only the latency changed; Pulso's wave moves on every sample.
            assert_eq!(regions.len(), if rocio { 2 } else { 1 });
            model.latency_history.push(Some(41.0));
            for region in regions {
                live.invalidate_region(region);
            }
            let mut actions = ScreenActions::default();
            let outcome = live.frame(PointerInput::default(), |ui| {
                build(ui, &mut model, &mut actions)
            });
            assert!(outcome.partial);
            let mut full = Panel::with_appearance(1280, 800, Appearance::CreamBubbles).unwrap();
            frame(&mut full, &mut model, PointerInput::default());
            assert!(
                live.canvas().pixels() == full.canvas().pixels(),
                "rocio {rocio}: region and full repaints differ"
            );
        }
    }

    #[test]
    fn stats_regions_give_way_to_a_full_repaint_when_the_page_changes() {
        let mut model = lens_model(Tab::Stats);
        model.stats = streaming_stats(38.0, 72.0);
        let theme = Theme::default();
        let bounds = Rect::new(0.0, 0.0, 1280.0, 800.0);
        // Video went away: the «no video» line moves every row.
        let before = std::mem::take(&mut model.stats);
        assert!(stats_live_regions(&theme, bounds, &model, &before).is_none());
        // Another page is open.
        model.stats = before.clone();
        model.tab = tab_index(Tab::Stream);
        assert!(stats_live_regions(&theme, bounds, &model, &before).is_none());
        // Same numbers: only Pulso's wave, nothing on the flat page.
        model.tab = tab_index(Tab::Stats);
        let same = stats_live_regions(&theme, bounds, &model, &before).unwrap();
        assert_eq!(same.len(), 1);
        model.rocio = false;
        let same = stats_live_regions(&theme, bounds, &model, &before).unwrap();
        assert!(same.is_empty());
    }

    /// The lens's PC screen with three PCs, connected to the first.
    fn pc_lens() -> MenuModel {
        let mut model = lens_model(Tab::Connect);
        with_session(&mut model);
        model
    }

    /// Centers of the PC pills and of the bottom row (default theme):
    /// the page starts at (144, 144) and is 992 × 600.
    const PILLS_X: f32 = 800.0;
    const PILL_Y: [f32; 3] = [226.0, 314.0, 402.0];
    const BAR_Y: f32 = 712.0;

    #[test]
    fn pc_screen_connects_to_a_pill_but_not_to_the_current_or_an_old_pc() {
        let mut model = pc_lens();
        let mut panel = panel();
        frame(&mut panel, &mut model, PointerInput::default());
        let actions = click(&mut panel, &mut model, Point::new(PILLS_X, PILL_Y[0]));
        assert!(actions.connect.is_none(), "already connected to it");
        let actions = click(&mut panel, &mut model, Point::new(PILLS_X, PILL_Y[2]));
        assert!(actions.connect.is_none(), "incompatible version");
        let actions = click(&mut panel, &mut model, Point::new(PILLS_X, PILL_Y[1]));
        let request = actions.connect.expect("the busy PC can be chosen");
        assert_eq!(request.endpoints, model.connect.servers[1].endpoints);
        assert_eq!(request.server_id, Some(model.connect.servers[1].server_id));
    }

    #[test]
    fn pc_screen_bottom_row_toggles_types_and_disconnects() {
        let mut model = pc_lens();
        let mut panel = panel();
        frame(&mut panel, &mut model, PointerInput::default());
        let autoconnect = model.connect.autoconnect;
        let actions = click(&mut panel, &mut model, Point::new(300.0, BAR_Y));
        assert!(actions.autoconnect_changed);
        assert_ne!(model.connect.autoconnect, autoconnect);
        let actions = click(&mut panel, &mut model, Point::new(1026.0, BAR_Y));
        assert!(actions.disconnect);
        // Without a target, the same button reconnects to the remembered PC.
        model.connect.target = None;
        frame(&mut panel, &mut model, PointerInput::default());
        let actions = click(&mut panel, &mut model, Point::new(1026.0, BAR_Y));
        assert_eq!(
            actions.connect.map(|r| r.endpoints),
            model.connect.remembered
        );
        // Manual IP opens the keypad page in the lens too.
        frame(&mut panel, &mut model, PointerInput::default());
        let pc_screen = canvas_hash(panel.canvas());
        click(&mut panel, &mut model, Point::new(794.0, BAR_Y));
        assert_eq!(model.connect.manual.as_deref(), Some(""));
        frame(&mut panel, &mut model, PointerInput::default());
        assert_ne!(canvas_hash(panel.canvas()), pc_screen);
    }

    #[test]
    fn pc_drop_has_no_sub_tabs_and_connection_shows_the_pc_screen() {
        let mut connect = pc_lens();
        let mut connection = pc_lens();
        connection.tab = tab_index(Tab::Connection);
        let (mut a, mut b) = (panel(), panel());
        frame(&mut a, &mut connect, PointerInput::default());
        frame(&mut b, &mut connection, PointerInput::default());
        assert_eq!(canvas_hash(a.canvas()), canvas_hash(b.canvas()));
        assert_eq!(super::super::rocio::Bubble::Pc.tabs(), &[Tab::Connect]);
    }

    #[test]
    fn pulso_waits_for_video_and_then_shows_the_numbers() {
        let mut model = lens_model(Tab::Stats);
        let mut panel = panel();
        frame(&mut panel, &mut model, PointerInput::default());
        let waiting = canvas_hash(panel.canvas());
        with_session(&mut model);
        panel.invalidate();
        frame(&mut panel, &mut model, PointerInput::default());
        assert_ne!(canvas_hash(panel.canvas()), waiting);
        assert_eq!(pulso_figures(&model.stats), ["38", "72", "4.2 ms", "3"]);
        assert_eq!(
            pulso_figures(&StatsView::default()),
            ["-", "-", "-", "0"],
            "Latin-1 dash, not an em dash"
        );
    }

    #[test]
    fn pc_and_pulso_texts_fit_in_every_appearance_and_language() {
        // Pill: 656 wide, its status at most 40 % of it after the ends.
        let pill_inner = 656.0 - 2.0 * 30.0;
        let button = PC_BUTTON - 2.0 * PC_BAR * 0.5 * 0.6;
        let toggle = PC_TOGGLE - 84.0 - 14.0;
        let core = PC_CORE * 0.8;
        for appearance in snail_ui::Appearance::ALL {
            let mut fonts = snail_ui::Fonts::with_set(appearance.font_category().set()).unwrap();
            let theme = appearance.theme();
            let small = theme.text_style(TextRole::Small);
            let bold_small = snail_ui::TextStyle {
                weight: snail_ui::Weight::Bold,
                ..small
            };
            let strong = theme.text_style(TextRole::BodyStrong);
            let body = theme.text_style(TextRole::Body);
            let dim = theme.text_style(TextRole::Dim);
            for language in Language::ALL {
                for status in [
                    TextId::PcConnectedShort,
                    TextId::PcAvailable,
                    TextId::ServerBusyShort,
                    TextId::ServerIncompatible,
                    TextId::StateConnecting,
                    TextId::StateRetrying,
                    TextId::StateStopped,
                    TextId::NotConnected,
                ] {
                    let text = status.text(language);
                    let width = fonts.measure(bold_small, text);
                    assert!(
                        width <= pill_inner * 0.4,
                        "{text} in {appearance:?}: {width}"
                    );
                }
                for label in [TextId::ManualIp, TextId::Connect, TextId::Disconnect] {
                    let text = label.text(language);
                    let width = fonts.measure(strong, text);
                    assert!(width <= button, "{text} in {appearance:?}: {width}");
                }
                let text = TextId::AutoConnect.text(language);
                assert!(
                    fonts.measure(body, text) <= toggle,
                    "{text} in {appearance:?}"
                );
                for line in [
                    TextId::NotConnected,
                    TextId::PcConnectedShort,
                    TextId::PickAPc,
                    TextId::StateConnecting,
                    TextId::StateSyncingClock,
                ] {
                    let text = line.text(language);
                    let width = fonts.measure(bold_small, text);
                    assert!(width <= core, "{text} in {appearance:?}: {width}");
                }
                let round_trip = format!("12.5 ms {}", TextId::RoundTripShort.text(language));
                assert!(fonts.measure(bold_small, &round_trip) <= core);
                let p95 = format!(
                    "{} · p95 152 ms",
                    TextId::LastFortyFiveSeconds.text(language)
                );
                assert!(fonts.measure(dim, &p95) <= 498.0 - 8.0, "{p95}");
            }
        }
    }

    /// Audio (v0.9) and desktop video (settings 22–23) on top of
    /// [`streaming_with_settings`]: what the Imagen and Audio screens show.
    fn lens_settings() -> Vec<SettingDescriptor> {
        let u32_range = |minimum, maximum, step| SettingRange::U32 {
            minimum,
            maximum,
            step,
        };
        let entry = |id, value, range| SettingDescriptor {
            id,
            value,
            range,
            apply: SettingApply::Live,
        };
        vec![
            entry(
                SettingId::AUDIO_ENABLED,
                SettingValue::Bool(true),
                SettingRange::Bool,
            ),
            entry(
                SettingId::AUDIO_VOLUME_PERCENT,
                SettingValue::U32(80),
                u32_range(0, 150, 5),
            ),
            entry(
                SettingId::MIC_ENABLED,
                SettingValue::Bool(false),
                SettingRange::Bool,
            ),
            entry(
                SettingId::MIC_GAIN_PERCENT,
                SettingValue::U32(120),
                u32_range(0, 200, 5),
            ),
            entry(
                SettingId::DESKTOP_RESOLUTION,
                SettingValue::Enum(1),
                SettingRange::Enum { options: 4 },
            ),
            entry(
                SettingId::DESKTOP_BITRATE_KBPS,
                SettingValue::U32(20_000),
                u32_range(2_000, 50_000, 1_000),
            ),
        ]
    }

    /// The lens on `tab` while streaming, with every setting of
    /// [`lens_settings`], a 1440p monitor and three refresh rates.
    fn imagen_lens(tab: Tab) -> MenuModel {
        let mut model = desktop_session(Some(81));
        model.rocio = true;
        model.tab = tab_index(tab);
        model.display_refresh = DisplayRefresh::new(90.0, &[72.0, 80.0, 90.0, 120.0]);
        if let Some(snapshot) = model.remote.settings.snapshot.as_mut() {
            snapshot.settings.extend(lens_settings());
        }
        model
    }

    /// Rows of the Imagen screens on the default theme's lens page, which
    /// starts at (144, 144) and is 992 × 600.
    fn imagen_rows() -> (Rect, f32, f32, f32) {
        let page = lens_page();
        let preset_stops = page.y + RULE + MODULE_HEAD + READOUT + 24.0;
        let second_row = page.y + RULE + MODULE_HEAD + READOUT + STOP_SCALE + MODULE_GAP;
        let ruler = second_row + RULE + MODULE_HEAD + RULER * 0.5;
        (page, preset_stops, second_row, ruler)
    }

    #[test]
    fn stream_screen_edits_with_stops_rulers_switches_and_selections() {
        let mut panel = panel();
        let mut model = imagen_lens(Tab::Stream);
        frame(&mut panel, &mut model, PointerInput::default());
        let (page, stops, second_row, ruler) = imagen_rows();
        let [left, right] = page.columns::<2>(GUTTER);

        // Bitrate: halfway along the ruler (1 to 100 Mbps).
        let track = left.inset_xy(28.0, 0.0);
        click(&mut panel, &mut model, Point::new(track.center().x, ruler));
        let kbps = model.remote.u32(SettingId::BITRATE_KBPS).unwrap();
        assert!((49_000..=52_000).contains(&kbps), "{kbps}");

        // Switches under the rulers.
        let switch_y = second_row + RULE + MODULE_HEAD + RULER + 8.0 + CONTROL * 0.5;
        click(&mut panel, &mut model, Point::new(left.x + 40.0, switch_y));
        assert_eq!(model.remote.bool(SettingId::ABR), Some(false));
        click(&mut panel, &mut model, Point::new(right.x + 40.0, switch_y));
        assert_eq!(model.remote.bool(SettingId::AUTO_DRS), Some(true));

        // Codec and resampling.
        let select_y = second_row
            + RULE
            + MODULE_HEAD
            + RULER
            + RULER_SWITCH
            + MODULE_GAP
            + RULE
            + MODULE_HEAD
            + CONTROL * 0.5;
        let codec_cell = (CODEC_W - 8.0) / 3.0;
        let hevc = Point::new(page.x + 4.0 + codec_cell * 2.5, select_y);
        click(&mut panel, &mut model, hevc);
        assert_eq!(model.remote.choice(SettingId::CODEC), Some(2));
        // Resample: 4 options (SGSR) when the server announces 4, 3 options on older servers.
        let resample_x = page.x + CODEC_W + GUTTER;
        let resample_w = page.w - CODEC_W - GUTTER - 8.0;
        let lanczos = Point::new(resample_x + 60.0, select_y);
        click(&mut panel, &mut model, lanczos);
        assert_eq!(model.remote.choice(SettingId::RESAMPLE), Some(0));
        let fourth = Point::new(resample_x + 4.0 + resample_w * 0.875, select_y);
        click(&mut panel, &mut model, fourth);
        assert_eq!(model.remote.choice(SettingId::RESAMPLE), Some(2));

        if let Some(snapshot) = model.remote.settings.snapshot.as_mut() {
            if let Some(entry) = snapshot
                .settings
                .iter_mut()
                .find(|entry| entry.id == SettingId::RESAMPLE)
            {
                entry.range = SettingRange::Enum { options: 4 };
            }
        }
        frame(&mut panel, &mut model, PointerInput::default());
        click(&mut panel, &mut model, fourth);
        assert_eq!(model.remote.choice(SettingId::RESAMPLE), Some(3));

        // «Low» is the first stop: width, height and bitrate change.
        let low = Point::new(page.x + page.w / 10.0, stops);
        click(&mut panel, &mut model, low);
        assert_eq!(model.remote.preset(), Some(0));
        assert_eq!(model.remote.u32(SettingId::EYE_WIDTH), Some(1_280));
        assert_eq!(model.remote.bool(SettingId::AUTO_DRS), Some(true));
    }

    #[test]
    fn display_screen_picks_the_rate_the_optics_and_the_desktop_video() {
        let mut panel = panel();
        let mut model = imagen_lens(Tab::Display);
        frame(&mut panel, &mut model, PointerInput::default());
        let (page, stops, second_row, ruler) = imagen_rows();
        let [left, right] = page.columns::<2>(GUTTER);

        // 72, 80, 90, 120: the last stop.
        let stop = left.w / 4.0;
        let actions = click(
            &mut panel,
            &mut model,
            Point::new(left.x + stop * 3.5, stops),
        );
        assert_eq!(actions.refresh_hz, Some(120.0));

        // The optics sit level with the big figure; «on reopen» appears.
        let before = model.optics;
        frame(&mut panel, &mut model, PointerInput::default());
        let unchanged = canvas_hash(panel.canvas());
        let other = 1 - before;
        let cell = (right.w - 8.0) / 2.0;
        let optics_y = page.y + RULE + MODULE_HEAD + READOUT * 0.5;
        let point = Point::new(right.x + 4.0 + cell * (other as f32 + 0.5), optics_y);
        let actions = click(&mut panel, &mut model, point);
        assert!(actions.optics_changed);
        assert_eq!(model.optics, other);
        frame(&mut panel, &mut model, PointerInput::default());
        assert_ne!(canvas_hash(panel.canvas()), unchanged);

        // 720p is the third bar; the desktop bitrate ruler starts at 2.
        let bar = (left.w - 3.0 * 14.0) / 4.0;
        let bars_y = second_row + RULE + MODULE_HEAD + DESKTOP_BARS * 0.6;
        let seven_twenty = Point::new(left.x + (bar + 14.0) * 2.0 + bar * 0.5, bars_y);
        click(&mut panel, &mut model, seven_twenty);
        assert_eq!(model.remote.choice(SettingId::DESKTOP_RESOLUTION), Some(2));
        let low = Point::new(right.x + 28.0, ruler);
        click(&mut panel, &mut model, low);
        assert_eq!(
            model.remote.u32(SettingId::DESKTOP_BITRATE_KBPS),
            Some(2_000)
        );
    }

    #[test]
    fn audio_screen_fills_a_drop_and_switches_but_a_drained_drop_does_not_move() {
        let mut panel = panel();
        let mut model = imagen_lens(Tab::Audio);
        frame(&mut panel, &mut model, PointerInput::default());
        let page = lens_page();
        let mut area = page;
        area.take_bottom(NOTICE_LINE);
        let [left, right] = area.columns::<2>(GUTTER);
        let mut column = left;
        column.take_top(LEVEL_CAPTION + 12.0);
        column.take_bottom(CONTROL + 12.0);
        let diameter = column.w.min(column.h).min(LEVEL_DROP);
        let bottom = column.center().y + diameter * 0.5;

        // Three quarters up the drop of 0-150 %.
        let point = Point::new(left.center().x, bottom - diameter * 0.75);
        click(&mut panel, &mut model, point);
        let volume = model.remote.u32(SettingId::AUDIO_VOLUME_PERCENT).unwrap();
        assert!((110..=115).contains(&volume), "{volume}");
        // The microphone is off: its drop is drained and ignores drags.
        let point = Point::new(right.center().x, bottom - diameter * 0.25);
        click(&mut panel, &mut model, point);
        assert_eq!(model.remote.u32(SettingId::MIC_GAIN_PERCENT), Some(120));

        let switch_y = area.bottom() - CONTROL * 0.5;
        let channel = |column: Rect| column.center().x - LEVEL_SWITCH * 0.5 + 40.0;
        click(&mut panel, &mut model, Point::new(channel(left), switch_y));
        assert_eq!(model.remote.bool(SettingId::AUDIO_ENABLED), Some(false));
        click(&mut panel, &mut model, Point::new(channel(right), switch_y));
        assert_eq!(model.remote.bool(SettingId::MIC_ENABLED), Some(true));
        click(&mut panel, &mut model, point);
        let gain = model.remote.u32(SettingId::MIC_GAIN_PERCENT).unwrap();
        assert!((45..=55).contains(&gain), "{gain}");
    }

    #[test]
    fn imagen_and_audio_say_why_without_the_pcs_settings() {
        for tab in [Tab::Stream, Tab::Audio] {
            let mut panel = panel();
            let mut model = lens_model(tab);
            frame(&mut panel, &mut model, PointerInput::default());
            let (page, stops, ..) = imagen_rows();
            click_grid_does_nothing(&mut panel, &mut model, page, stops);
            assert!(model.remote.take_edits().is_empty(), "{tab:?}");
        }
        // Pantalla keeps the headset's own settings without a PC.
        let mut panel = panel();
        let mut model = lens_model(Tab::Display);
        model.display_refresh = DisplayRefresh::new(72.0, &[72.0, 90.0]);
        let (page, stops, ..) = imagen_rows();
        let [left, _] = page.columns::<2>(GUTTER);
        frame(&mut panel, &mut model, PointerInput::default());
        let actions = click(
            &mut panel,
            &mut model,
            Point::new(left.x + left.w * 0.75, stops),
        );
        assert_eq!(actions.refresh_hz, Some(90.0));
    }

    fn click_grid_does_nothing(panel: &mut Panel, model: &mut MenuModel, page: Rect, y: f32) {
        let mut x = page.x + 20.0;
        while x < page.right() {
            let actions = click(panel, model, Point::new(x, y));
            assert!(actions.refresh_hz.is_none() && !actions.optics_changed);
            x += 60.0;
        }
    }

    #[test]
    fn imagen_and_audio_texts_fit_in_every_appearance_and_language() {
        let page = lens_page();
        let column = (page.w - GUTTER) / 2.0;
        let codec_cell = (CODEC_W - 8.0) / 3.0 - 24.0;
        let resample_cell = (page.w - CODEC_W - GUTTER - 8.0) / 4.0 - 24.0;
        let optics_cell = (column - 8.0) / 2.0 - 24.0;
        let stop = page.w / 5.0 - 12.0;
        let toggle = 84.0 + 14.0;
        for appearance in snail_ui::Appearance::ALL {
            let mut fonts = snail_ui::Fonts::with_set(appearance.font_category().set()).unwrap();
            let theme = appearance.theme();
            let eyebrow = theme.text_style(TextRole::Eyebrow);
            let small = theme.text_style(TextRole::Small);
            let value = theme.text_style(TextRole::Value);
            let strong = theme.text_style(TextRole::BodyStrong);
            let body = theme.text_style(TextRole::Body);
            let dim = theme.text_style(TextRole::Dim);
            let hero = theme.text_style(TextRole::Hero).tabular();
            for language in Language::ALL {
                let tr = |id: TextId| id.text(language);
                let mut fits = |style, text: &str, room: f32| {
                    let width = fonts.measure(style, text);
                    assert!(width <= room, "{text} in {appearance:?}: {width} > {room}");
                    width
                };
                // Module titles with the note or the readout beside them.
                for (title, note, room) in [
                    (TextId::Codec, TextId::OnServerRestart, CODEC_W),
                    (TextId::Codec, TextId::RestartsStream, CODEC_W),
                    (TextId::Optics, TextId::OnReopen, column),
                    (
                        TextId::QualityPreset,
                        TextId::AutoDrsMayLowerQuality,
                        page.w,
                    ),
                ] {
                    let used = fits(eyebrow, tr(title), room);
                    fits(small, tr(note), room - used - 12.0 - 20.0);
                }
                for (title, readout) in [
                    (TextId::Bitrate, "200 Mbps".to_owned()),
                    (
                        TextId::RenderScale,
                        format!("{} 50-200 %", tr(TextId::Auto)),
                    ),
                    (TextId::DesktopBitrate, "50 Mbps".to_owned()),
                    (TextId::DesktopResolution, String::new()),
                ] {
                    let used = fits(value, &readout, column * 0.5);
                    fits(eyebrow, tr(title), column - used - 12.0);
                }
                for name in ["Auto", "H.264", "HEVC"] {
                    fits(strong, name, codec_cell);
                }
                for name in RESAMPLE_NAMES {
                    fits(strong, name, resample_cell);
                }
                for name in [TextId::OpticsNominal, TextId::OpticsHeadset] {
                    fits(strong, tr(name), optics_cell);
                }
                for name in PRESETS
                    .iter()
                    .map(|preset| preset.name)
                    .chain([TextId::PresetCustom])
                {
                    fits(strong, tr(name), stop);
                }
                for label in [TextId::AdaptiveBitrate, TextId::AutoDrs] {
                    fits(body, tr(label), column - toggle);
                }
                for label in [TextId::Audio, TextId::Microphone] {
                    fits(body, tr(label), LEVEL_SWITCH - toggle);
                }
                for caption in [TextId::WhatYouHear, TextId::WhatYouSay] {
                    fits(strong, tr(caption), column);
                }
                fits(hero, "150 %", LEVEL_DROP * 0.6);
                fits(dim, tr(TextId::DesktopVideoHint), page.w);
                fits(small, tr(TextId::ChangeStale), page.w - 20.0);
            }
        }
    }
}
