//! Widget gallery laid out like the planned menu (UX-9). Used by the golden
//! image tests and `examples/render_demo.rs`; not the final screens.

use crate::appearance::Appearance;
use crate::canvas::goo::{GooField, GooShape};
use crate::canvas::goo_scene::{GooScene, GooSprite};
use crate::canvas::Canvas;
use crate::fonts::Align;
use crate::geom::{Point, Rect};
use crate::i18n::{Language, TextId};
use crate::icons::{battery_color, draw_battery, draw_battery_ring, draw_icon, Icon};
use crate::math;
use crate::theme::TextRole;
use crate::ui::{ListItem, ToastKind, Ui};

/// Values the gallery edits.
#[derive(Clone, Debug, PartialEq)]
pub struct DemoState {
    pub tab: usize,
    pub server: Option<usize>,
    pub manual_ip: String,
    pub preset: usize,
    pub render_scale: f32,
    pub bitrate_mbps: f32,
    pub adaptive_bitrate: bool,
    pub dynamic_resolution: bool,
    pub codec: usize,
    pub language: usize,
    pub hold_seconds: f32,
    pub hold_progress: f32,
    pub close_requested: bool,
}

impl Default for DemoState {
    fn default() -> Self {
        Self {
            tab: 0,
            server: Some(0),
            manual_ip: "192.168.1.".to_owned(),
            preset: 2,
            render_scale: 100.0,
            bitrate_mbps: 65.0,
            adaptive_bitrate: true,
            dynamic_resolution: false,
            codec: 0,
            language: 0,
            hold_seconds: 3.0,
            hold_progress: 0.66,
            close_requested: false,
        }
    }
}

pub const TABS: [TextId; 7] = [
    TextId::TabConnect,
    TextId::TabStream,
    TextId::TabDisplay,
    TextId::TabDesktop,
    TextId::TabStats,
    TextId::TabConnection,
    TextId::TabGeneral,
];

/// Builds the gallery; returns the language the user picked.
pub fn build(ui: &mut Ui<'_>, state: &mut DemoState) -> Language {
    let theme = *ui.theme();
    ui.background();
    let mut area = ui.bounds().inset(theme.padding);

    let mut header = area.take_top(56.0);
    let close = header.take_right(56.0);
    ui.label(
        header,
        TextRole::Title,
        Align::Start,
        ui.tr(TextId::AppTitle),
    );
    let status = Rect::new(header.x + 180.0, header.y, header.w - 180.0, header.h);
    ui.label_colored(
        status,
        TextRole::Small,
        theme.accent,
        ui.tr(TextId::StateStreaming),
    );
    if ui.close_button("close", close).clicked {
        state.close_requested = true;
    }
    area.take_top(theme.gap);

    let sidebar = area.take_left(260.0);
    area.take_left(theme.padding);
    let labels: Vec<&str> = TABS.iter().map(|id| ui.tr(*id)).collect();
    ui.tabs("tabs", sidebar, &labels, &mut state.tab);

    match state.tab {
        0 => connect(ui, area, state),
        1 => stream(ui, area, state),
        6 => general(ui, area, state),
        _ => {
            ui.card(area);
            ui.label(
                area.inset(theme.padding),
                TextRole::Dim,
                Align::Center,
                ui.tr(TextId::NotSupportedByPc),
            );
        }
    }
    if state.language == 1 {
        Language::Spanish
    } else {
        Language::English
    }
}

fn connect(ui: &mut Ui<'_>, mut area: Rect, state: &mut DemoState) {
    let theme = *ui.theme();
    let mut right = area.take_right(360.0);
    area.take_right(theme.padding);
    let title = area.take_top(44.0);
    ui.label(
        title,
        TextRole::BodyStrong,
        Align::Start,
        ui.tr(TextId::PcsOnNetwork),
    );
    let mut list_area = area;
    let toast = list_area.take_bottom(64.0);
    list_area.take_bottom(theme.gap);
    let items = [
        ListItem {
            title: "workstation-arc",
            subtitle: Some("192.168.1.20 • 0.6"),
        },
        ListItem {
            title: "living-room-pc",
            subtitle: Some("192.168.1.31 • 0.5"),
        },
        ListItem {
            title: "Configuración ñandú",
            subtitle: Some("¿Señal? ¡Sí! — 192.168.1.44"),
        },
    ];
    ui.list("servers", list_area, &items, &mut state.server);
    ui.toast(
        toast,
        ToastKind::Warning,
        ui.tr(TextId::StateCompatibilityMode),
    );

    let label = right.take_top(44.0);
    ui.label(
        label,
        TextRole::BodyStrong,
        Align::Start,
        ui.tr(TextId::ManualIp),
    );
    let field = right.take_top(56.0);
    ui.card(field);
    let ip = state.manual_ip.clone();
    ui.label(field.inset_xy(16.0, 0.0), TextRole::Body, Align::Start, &ip);
    right.take_top(theme.gap);
    let connect = right.take_bottom(60.0);
    right.take_bottom(theme.gap);
    ui.keypad("keypad", right, &mut state.manual_ip, 15);
    ui.primary_button("connect", connect, ui.tr(TextId::Connect));
}

fn stream(ui: &mut Ui<'_>, mut area: Rect, state: &mut DemoState) {
    let theme = *ui.theme();
    let row = theme.row_height;
    let label = area.take_top(40.0);
    ui.label(
        label,
        TextRole::BodyStrong,
        Align::Start,
        ui.tr(TextId::QualityPreset),
    );
    let presets = [
        ui.tr(TextId::PresetLow),
        ui.tr(TextId::PresetMedium),
        ui.tr(TextId::PresetHigh),
        ui.tr(TextId::PresetUltra),
        ui.tr(TextId::PresetCustom),
    ];
    ui.segmented("preset", area.take_top(56.0), &presets, &mut state.preset);
    area.take_top(theme.gap * 2.0);
    let scale_text = format!("{:.0} %", state.render_scale);
    ui.slider(
        "scale",
        area.take_top(row * 1.3),
        ui.tr(TextId::RenderScale),
        &scale_text,
        &mut state.render_scale,
        50.0,
        150.0,
        5.0,
    );
    let bitrate_text = format!("{:.0} Mbps", state.bitrate_mbps);
    ui.slider(
        "bitrate",
        area.take_top(row * 1.3),
        ui.tr(TextId::Bitrate),
        &bitrate_text,
        &mut state.bitrate_mbps,
        10.0,
        100.0,
        5.0,
    );
    ui.toggle(
        "abr",
        area.take_top(row),
        ui.tr(TextId::AdaptiveBitrate),
        &mut state.adaptive_bitrate,
    );
    ui.toggle(
        "drs",
        area.take_top(row),
        ui.tr(TextId::DynamicResolution),
        &mut state.dynamic_resolution,
    );
    area.take_top(theme.gap);
    let mut codec_row = area.take_top(56.0);
    let codec_label = codec_row.take_left(220.0);
    ui.label(
        codec_label,
        TextRole::Body,
        Align::Start,
        ui.tr(TextId::Codec),
    );
    let codecs = [ui.tr(TextId::Auto), "H.264", "HEVC"];
    ui.segmented("codec", codec_row, &codecs, &mut state.codec);
    let hint = area.take_top(40.0);
    ui.label(
        hint,
        TextRole::Dim,
        Align::End,
        ui.tr(TextId::RestartsStream),
    );
}

fn general(ui: &mut Ui<'_>, mut area: Rect, state: &mut DemoState) {
    let theme = *ui.theme();
    let mut language_row = area.take_top(56.0);
    let label = language_row.take_left(260.0);
    ui.label(label, TextRole::Body, Align::Start, ui.tr(TextId::Language));
    let names = [
        Language::English.native_name(),
        Language::Spanish.native_name(),
    ];
    ui.segmented("language", language_row, &names, &mut state.language);
    area.take_top(theme.gap * 2.0);
    let hold_text = format!("{:.1} s", state.hold_seconds);
    ui.slider(
        "hold",
        area.take_top(theme.row_height * 1.3),
        ui.tr(TextId::MenuHoldTime),
        &hold_text,
        &mut state.hold_seconds,
        2.0,
        5.0,
        0.5,
    );
    area.take_top(theme.gap * 2.0);
    let ring_area = area.take_top(200.0);
    let center = Point::new(ring_area.x + 100.0, ring_area.center().y);
    ui.progress_ring(center, 70.0, 14.0, state.hold_progress);
    let text = Rect::new(
        ring_area.x + 220.0,
        ring_area.y,
        ring_area.w - 220.0,
        ring_area.h,
    );
    ui.label(
        text,
        TextRole::Body,
        Align::Start,
        ui.tr(TextId::HoldBToOpen),
    );
}

/// Size of the [`rocio`] scene.
pub const ROCIO_SIZE: (u32, u32) = (800, 500);

/// Still frame of the «Rocío» menu in one appearance, without text: five
/// resting drops (one mid-flight, squashed), the active drop joined to the
/// lens by a liquid neck, and the lens plate with placeholder rows. Used by
/// the golden images and `render_demo`; the real menu arrives in BUB-6.
pub fn rocio(appearance: Appearance) -> Canvas {
    let (width, height) = ROCIO_SIZE;
    let mut canvas = Canvas::new(width, height);
    let style = appearance.liquid();
    let theme = appearance.theme();
    let on_liquid = appearance.on_liquid();

    let lens = Rect::new(300.0, 50.0, 460.0, 400.0);
    let active = Point::new(232.0, 250.0);
    let resting = [
        (Point::new(104.0, 84.0), 1.0, Point::new(1.0, 0.0)),
        (Point::new(66.0, 205.0), 1.22, Point::new(0.8, -0.6)),
        (Point::new(72.0, 335.0), 1.0, Point::new(1.0, 0.0)),
        (Point::new(132.0, 446.0), 1.0, Point::new(1.0, 0.0)),
        (Point::new(212.0, 112.0), 1.0, Point::new(1.0, 0.0)),
    ];

    let mut field = GooField::new(30.0);
    field.push(GooShape::rounded_rect(lens, 44.0));
    field.push(GooShape::circle(active, 50.0));
    field.push(GooShape::circle(Point::new(292.0, 250.0), 20.0));
    for (center, stretch, axis) in resting {
        field.push(GooShape::drop(center, 40.0, stretch, axis));
    }
    canvas.goo(&field, &style);

    // Lens plate and placeholder rows, as the lens screen will sit there.
    let plate = lens.inset(style.rim_width + 6.0);
    canvas.fill_rounded_rect(plate, 32.0, appearance.lens_plate());
    let mut row = Rect::new(plate.x + 28.0, plate.y + 30.0, plate.w - 56.0, 22.0);
    canvas.fill_rounded_rect(Rect::new(row.x, row.y, 180.0, 26.0), 13.0, theme.text);
    row = row.translate(0.0, 56.0);
    for index in 0..4 {
        let card = Rect::new(row.x, row.y, row.w, 56.0);
        let fill = if index == 1 {
            theme.surface_active
        } else {
            theme.surface
        };
        canvas.fill_rounded_rect(card, theme.small_radius, fill);
        canvas.fill_rounded_rect(
            Rect::new(card.x + 18.0, card.y + 21.0, 150.0, 14.0),
            7.0,
            theme.text_dim,
        );
        row = row.translate(0.0, 68.0);
    }
    let bar = Rect::new(row.x, row.y + 6.0, row.w, 12.0);
    canvas.fill_rounded_rect(bar, 6.0, theme.border);
    canvas.fill_rounded_rect(
        Rect::new(bar.x, bar.y, bar.w * 0.62, bar.h),
        6.0,
        theme.accent,
    );

    // Icon placeholders: rings on resting drops, a filled accent dot on the
    // active one.
    for (center, _, _) in resting {
        canvas.stroke_arc(center, 13.0, 4.0, 0.0, 1.0, on_liquid);
    }
    canvas.fill_circle(active, 17.0, theme.accent);
    canvas.stroke_arc(active, 25.0, 3.0, 0.0, 1.0, on_liquid);
    canvas
}

/// Size of the atlas of [`rocio_scene`].
pub const ROCIO_ATLAS_SIZE: (u32, u32) = (512, 512);

const ROCIO_LENS: Rect = Rect::new(300.0, 50.0, 460.0, 400.0);
const ROCIO_ACTIVE: Point = Point::new(232.0, 250.0);
const ROCIO_RESTING: [(Point, f32, Point); 5] = [
    (Point::new(104.0, 84.0), 1.0, Point::new(1.0, 0.0)),
    (Point::new(66.0, 205.0), 1.22, Point::new(0.8, -0.6)),
    (Point::new(72.0, 335.0), 1.0, Point::new(1.0, 0.0)),
    (Point::new(132.0, 446.0), 1.0, Point::new(1.0, 0.0)),
    (Point::new(212.0, 112.0), 1.0, Point::new(1.0, 0.0)),
];
const ROCIO_RING_CELL: Rect = Rect::new(0.0, 400.0, 64.0, 64.0);
const ROCIO_DOT_CELL: Rect = Rect::new(64.0, 400.0, 64.0, 64.0);

/// Lens plate on the layer and its cell in the atlas (with a transparent
/// 1 px margin).
fn rocio_plate(appearance: Appearance) -> (Rect, Rect) {
    let plate = ROCIO_LENS.inset(appearance.liquid().rim_width + 6.0);
    let cell = Rect::new(0.0, 0.0, plate.w.ceil() + 2.0, plate.h.ceil() + 2.0);
    (plate, cell)
}

/// The [`rocio`] frame as a «Gota» layer scene: the liquid in a
/// [`GooScene`] and the lens screen and icons as sprites of an atlas, the way
/// the headset draws it (BUB-5). `seconds` animates the resting drops (a
/// slow bob and the squashed drop breathing) for the `debug=goo` demo and
/// GPU timing; `0` is the still frame of the golden image.
pub fn rocio_scene(appearance: Appearance, seconds: f32) -> (GooScene, Canvas) {
    (rocio_goo(appearance, seconds), rocio_atlas(appearance))
}

/// The atlas of [`rocio_scene`]: drawn once per appearance.
pub fn rocio_atlas(appearance: Appearance) -> Canvas {
    let theme = appearance.theme();
    let on_liquid = appearance.on_liquid();
    let (atlas_width, atlas_height) = ROCIO_ATLAS_SIZE;
    let mut atlas = Canvas::new(atlas_width, atlas_height);
    let (plate, _) = rocio_plate(appearance);
    let inner = Rect::new(1.0, 1.0, plate.w, plate.h);
    atlas.fill_rounded_rect(inner, 32.0, appearance.lens_plate());
    let mut row = Rect::new(inner.x + 28.0, inner.y + 30.0, inner.w - 56.0, 22.0);
    atlas.fill_rounded_rect(Rect::new(row.x, row.y, 180.0, 26.0), 13.0, theme.text);
    row = row.translate(0.0, 56.0);
    for index in 0..4 {
        let card = Rect::new(row.x, row.y, row.w, 56.0);
        let fill = if index == 1 {
            theme.surface_active
        } else {
            theme.surface
        };
        atlas.fill_rounded_rect(card, theme.small_radius, fill);
        atlas.fill_rounded_rect(
            Rect::new(card.x + 18.0, card.y + 21.0, 150.0, 14.0),
            7.0,
            theme.text_dim,
        );
        row = row.translate(0.0, 68.0);
    }
    let bar = Rect::new(row.x, row.y + 6.0, row.w, 12.0);
    atlas.fill_rounded_rect(bar, 6.0, theme.border);
    atlas.fill_rounded_rect(
        Rect::new(bar.x, bar.y, bar.w * 0.62, bar.h),
        6.0,
        theme.accent,
    );
    atlas.stroke_arc(ROCIO_RING_CELL.center(), 13.0, 4.0, 0.0, 1.0, on_liquid);
    atlas.fill_circle(ROCIO_DOT_CELL.center(), 17.0, theme.accent);
    atlas.stroke_arc(ROCIO_DOT_CELL.center(), 25.0, 3.0, 0.0, 1.0, on_liquid);
    atlas
}

/// The scene of [`rocio_scene`] at `seconds`, reading [`rocio_atlas`].
/// Cheap: no drawing, so it can run every frame.
pub fn rocio_goo(appearance: Appearance, seconds: f32) -> GooScene {
    let mut field = GooField::new(30.0);
    field.push(GooShape::rounded_rect(ROCIO_LENS, 44.0));
    field.push(GooShape::circle(ROCIO_ACTIVE, 50.0));
    field.push(GooShape::circle(Point::new(292.0, 250.0), 20.0));
    let mut icons = [GooSprite::new(ROCIO_RING_CELL, Point::default()); 5];
    for (index, (center, stretch, axis)) in ROCIO_RESTING.into_iter().enumerate() {
        let (sin, _) =
            math::sin_cos_turns(seconds / (3.4 + 0.45 * index as f32) + index as f32 * 0.23);
        let center = Point::new(center.x, center.y + 8.0 * sin);
        let stretch = if stretch == 1.0 {
            1.0
        } else {
            stretch + 0.12 * sin
        };
        field.push(GooShape::drop(center, 40.0, stretch, axis));
        icons[index] = GooSprite::new(ROCIO_RING_CELL, center).squashed(stretch, axis);
    }
    let mut scene = GooScene::new(field, appearance.liquid());
    let (plate, cell) = rocio_plate(appearance);
    scene.push_sprite(GooSprite::new(cell, plate.center()));
    for icon in icons {
        scene.push_sprite(icon);
    }
    scene.push_sprite(GooSprite::new(ROCIO_DOT_CELL, ROCIO_ACTIVE));
    scene
}

/// Size of the [`icon_sheet`].
pub const ICON_SHEET_SIZE: (u32, u32) = (1000, 470);

/// Every icon in one appearance: the six menu drops, the watch bubbles
/// (monitor, battery rings at 82 %, 22 % charging and 9 %) and the other
/// glyphs on drops, then all icons and three batteries small on the lens
/// plate. Used by the golden images and `render_demo`.
pub fn icon_sheet(appearance: Appearance) -> Canvas {
    let (width, height) = ICON_SHEET_SIZE;
    let mut canvas = Canvas::new(width, height);
    let theme = appearance.theme();
    let on_liquid = appearance.on_liquid();
    let menu = [
        Icon::Pc,
        Icon::Image,
        Icon::Desktop,
        Icon::Audio,
        Icon::Pulse,
        Icon::Settings,
    ];
    let menu_centers: Vec<Point> = (0..menu.len())
        .map(|i| Point::new(90.0 + i as f32 * 164.0, 78.0))
        .collect();
    // Second row: Monitor, three batteries, then four more glyphs.
    let second: Vec<Point> = (0..8)
        .map(|i| Point::new(70.0 + i as f32 * 123.0, 210.0))
        .collect();
    let mut field = GooField::new(16.0);
    for center in &menu_centers {
        field.push(GooShape::circle(*center, 58.0));
    }
    for (i, center) in second.iter().enumerate() {
        let radius = if (1..4).contains(&i) { 46.0 } else { 40.0 };
        field.push(GooShape::circle(*center, radius));
    }
    canvas.goo(&field, &appearance.liquid());
    for (icon, center) in menu.iter().zip(&menu_centers) {
        draw_icon(&mut canvas, *icon, *center, 54.0, on_liquid);
    }
    draw_icon(&mut canvas, Icon::Monitor, second[0], 40.0, on_liquid);
    for (center, level, charging) in [
        (second[1], 0.82, false),
        (second[2], 0.22, true),
        (second[3], 0.09, false),
    ] {
        let track = on_liquid.with_alpha(70);
        draw_battery_ring(
            &mut canvas,
            center,
            30.0,
            7.0,
            level,
            charging,
            track,
            battery_color(&theme, level),
        );
    }
    for (icon, center) in [Icon::Recenter, Icon::Power, Icon::Controller, Icon::Drop]
        .iter()
        .zip(&second[4..])
    {
        draw_icon(&mut canvas, *icon, *center, 40.0, on_liquid);
    }

    // Small icons on the lens plate, in the theme text color.
    let plate = Rect::new(20.0, 290.0, width as f32 - 40.0, 160.0);
    canvas.fill_rounded_rect(plate, 28.0, appearance.lens_plate());
    // 17 icons per row; the rest continue on the battery row, to the right.
    for (i, icon) in Icon::ALL.iter().enumerate() {
        let (column, row) = if i < 17 { (i, 0) } else { (i - 17 + 7, 1) };
        let center = Point::new(
            plate.x + 48.0 + column as f32 * 54.0,
            plate.y + 48.0 + row as f32 * 64.0,
        );
        draw_icon(&mut canvas, *icon, center, 28.0, theme.text);
    }
    for (i, (level, charging)) in [(0.82, false), (0.22, true), (0.09, false)]
        .iter()
        .enumerate()
    {
        let center = Point::new(plate.x + 60.0 + i as f32 * 110.0, plate.y + 112.0);
        draw_battery(
            &mut canvas,
            center,
            64.0,
            *level,
            *charging,
            theme.text,
            battery_color(&theme, *level),
        );
    }
    canvas
}

/// Size of the [`type_specimen`].
pub const TYPE_SPECIMEN_SIZE: (u32, u32) = (1040, 640);

/// Every text role of the lens in one appearance, Spanish on the left and
/// English on the right, on the lens plate. The two live Hero rows and the
/// two Value rows change their figures, so fixed-width digits show as
/// columns that line up.
/// Used by the golden images and `render_demo`.
pub fn type_specimen(appearance: Appearance) -> Canvas {
    use crate::fonts::Fonts;
    let (width, height) = TYPE_SPECIMEN_SIZE;
    let mut canvas = Canvas::new(width, height);
    let theme = appearance.theme();
    let mut fonts =
        Fonts::with_set(appearance.font_category().set()).expect("embedded fonts parse");
    let plate = Rect::new(0.0, 0.0, width as f32, height as f32);
    canvas.fill_rounded_rect(plate, 32.0, appearance.lens_plate());

    // `true`: the live variant of the role (Hero with fixed-width digits).
    let rows: [(TextRole, bool, [&str; 2], f32); 10] = [
        (TextRole::Title, false, ["Imagen", "Image"], 56.0),
        (TextRole::Hero, false, ["2064 × 2208", "2064 × 2208"], 84.0),
        (TextRole::Eyebrow, false, ["Latencia", "Latency"], 40.0),
        (TextRole::Hero, true, ["14.2 ms", "14.2 ms"], 84.0),
        (TextRole::Hero, true, ["81.0 ms", "81.0 ms"], 84.0),
        (TextRole::Eyebrow, false, ["Automático", "Automatic"], 40.0),
        (
            TextRole::Value,
            false,
            ["65 Mbps · 3.0 s", "65 Mbps · 3.0 s"],
            48.0,
        ),
        (
            TextRole::Value,
            false,
            ["118 Mbps · 4.5 s", "118 Mbps · 4.5 s"],
            48.0,
        ),
        (
            TextRole::Body,
            false,
            ["Conectado a ESTUDIO", "Connected to ESTUDIO"],
            44.0,
        ),
        (
            TextRole::Dim,
            false,
            ["Se aplica al reiniciar", "Applies on restart"],
            40.0,
        ),
    ];
    let column = (width as f32 - 96.0) * 0.5;
    let mut y = 36.0;
    for (role, live, texts, row_height) in rows {
        let style = theme.text_style(role);
        let style = if live { style.tabular() } else { style };
        for (index, text) in texts.iter().enumerate() {
            let x = 40.0 + index as f32 * (column + 16.0);
            let rect = Rect::new(x, y, column, row_height);
            fonts.draw_in(&mut canvas, style, rect, Align::Start, text);
        }
        y += row_height + 2.0;
    }
    canvas
}

/// Size of the panel of [`lens_skeleton`]: one lens plate.
pub const LENS_SKELETON_SIZE: (u32, u32) = (1040, 736);

/// The pieces every lens screen is built from (HUD-2), laid out once on a
/// lens plate: header with the title and status sentence, two «Gota» field
/// rows, two «Instrumento» modules and an accent note. Uses the language of
/// `ui`. Used by the golden images; not a real screen.
pub fn lens_skeleton(ui: &mut Ui<'_>) {
    let theme = *ui.theme();
    let bounds = ui.bounds();
    ui.plate(bounds, theme.background.with_alpha(235));
    let mut area = bounds.inset(theme.padding);

    let mut header = area.take_top(76.0);
    let close = header.take_right(60.0);
    ui.close_button("close", Rect::new(close.x, close.y + 8.0, 60.0, 60.0));
    header.take_right(theme.gap);
    let title = header.take_top(44.0);
    ui.label(
        title,
        TextRole::Title,
        Align::Start,
        ui.tr(TextId::DropImage),
    );
    let status = format!("{} · ESTUDIO", ui.tr(TextId::StateStreaming));
    ui.status_line(header, theme.accent_ink, &status);
    area.take_top(theme.gap);

    let row = area.take_top(crate::ui::FIELD_ROW);
    let control = ui.field_row(row, ui.tr(TextId::Language), None, 360.0);
    let mut language = 1;
    ui.segmented(
        "language",
        control.inset_xy(0.0, 10.0),
        &["English", "Español"],
        &mut language,
    );
    let row = area.take_top(crate::ui::FIELD_ROW);
    let help = ui.tr(TextId::AppliesNextAppStart);
    let control = ui.field_row(row, ui.tr(TextId::MenuHoldTime), Some(help), 360.0);
    let mut hold = 1;
    ui.segmented(
        "hold",
        control.inset_xy(0.0, 10.0),
        &["2.0 s", "3.0 s", "4.5 s"],
        &mut hold,
    );
    area.take_top(theme.gap * 2.0);

    let module = area.take_top(crate::ui::MODULE_HEAD + 2.0 + 76.0);
    let mut body = ui.module(module, ui.tr(TextId::Bitrate), Some("65 Mbps"));
    let scale = body.take_top(40.0);
    ui.rule(scale);
    let note = ui.tr(TextId::RestartsStream);
    ui.label_colored(body, TextRole::Small, theme.accent_ink, note);
    area.take_top(theme.gap);
    let module = area.take_top(crate::ui::MODULE_HEAD + 2.0 + 64.0);
    let mut body = ui.module(module, ui.tr(TextId::RenderScale), Some("100 %"));
    let scale = body.take_top(40.0);
    ui.rule(scale);
}

/// Values the [`gota_controls`] sheet edits.
#[derive(Clone, Debug, PartialEq)]
pub struct GotaState {
    pub codec: usize,
    pub optics: usize,
    pub auto_bitrate: bool,
    pub auto_resolution: bool,
    pub hold_seconds: f32,
    pub volume: f32,
    pub audio_on: bool,
    pub gain: f32,
    pub mic_on: bool,
}

impl Default for GotaState {
    fn default() -> Self {
        Self {
            codec: 1,
            optics: 0,
            auto_bitrate: true,
            auto_resolution: false,
            hold_seconds: 3.0,
            volume: 80.0,
            audio_on: true,
            gain: 120.0,
            mic_on: false,
        }
    }
}

/// The «Gota» controls of the lens (HUD-3) on a lens plate: liquid
/// selections, droplet toggles, the liquid slider and two level drops (one
/// off). Uses the language of `ui`; for goldens and click tests.
pub fn gota_controls(ui: &mut Ui<'_>, state: &mut GotaState) {
    let theme = *ui.theme();
    let bounds = ui.bounds();
    ui.plate(bounds, theme.background.with_alpha(235));
    let mut area = bounds.inset(theme.padding);
    let control = 520.0;

    let row = area.take_top(crate::ui::FIELD_ROW);
    let slot = ui.field_row(row, ui.tr(TextId::Codec), None, control);
    ui.liquid_select(
        "codec",
        slot.inset_xy(0.0, 8.0),
        &["Auto", "H.264", "HEVC"],
        &mut state.codec,
    );
    let row = area.take_top(crate::ui::FIELD_ROW);
    let slot = ui.field_row(row, ui.tr(TextId::Optics), None, control);
    let optics = [ui.tr(TextId::OpticsNominal), ui.tr(TextId::OpticsHeadset)];
    ui.liquid_select(
        "optics",
        slot.inset_xy(0.0, 8.0),
        &optics,
        &mut state.optics,
    );
    let row = area.take_top(crate::ui::FIELD_ROW);
    let mut slot = ui.field_row(row, ui.tr(TextId::Auto), None, control);
    let left = slot.take_left(control * 0.5);
    ui.drop_toggle(
        "auto_bitrate",
        left,
        Some(ui.tr(TextId::Bitrate)),
        &mut state.auto_bitrate,
    );
    ui.drop_toggle(
        "auto_resolution",
        slot,
        Some(ui.tr(TextId::AutoDrs)),
        &mut state.auto_resolution,
    );
    let row = area.take_top(crate::ui::FIELD_ROW);
    let help = ui.tr(TextId::AppliesNextAppStart);
    let slot = ui.field_row(row, ui.tr(TextId::MenuHoldTime), Some(help), control);
    let readout = format!("{:.1} s", state.hold_seconds);
    ui.liquid_slider(
        "hold",
        slot,
        &readout,
        &mut state.hold_seconds,
        2.0,
        5.0,
        0.5,
    );
    area.take_top(theme.gap * 2.0);
    ui.rule(area.take_top(2.0));
    area.take_top(theme.gap * 2.0);

    let mut drops = area;
    let half = drops.w * 0.5;
    let left = drops.take_left(half);
    let levels = [
        (
            "volume",
            left,
            &mut state.volume,
            150.0,
            &mut state.audio_on,
            TextId::Audio,
        ),
        (
            "gain",
            drops,
            &mut state.gain,
            200.0,
            &mut state.mic_on,
            TextId::Microphone,
        ),
    ];
    for (key, mut column, value, max, on, label) in levels {
        let toggle = column.take_bottom(56.0);
        let toggle = Rect::new(toggle.center().x - 130.0, toggle.y, 260.0, toggle.h);
        let readout = if *on {
            format!("{value:.0} %")
        } else {
            "0 %".to_owned()
        };
        ui.level_drop(key, column, &readout, value, max, 100.0, 5.0, *on);
        let toggle_key = format!("{key}_on");
        ui.drop_toggle(&toggle_key, toggle, Some(ui.tr(label)), on);
    }
}

/// Values the [`instrumento_controls`] sheet edits.
#[derive(Clone, Debug, PartialEq)]
pub struct InstrumentoState {
    pub preset: usize,
    pub bitrate: f32,
    pub render_scale: f32,
    pub refresh: usize,
    pub desktop: usize,
}

impl Default for InstrumentoState {
    fn default() -> Self {
        Self {
            preset: 3,
            bitrate: 110.0,
            render_scale: 120.0,
            refresh: 1,
            desktop: 1,
        }
    }
}

/// Resolution per eye and recommended bitrate of the presets, Low to Ultra.
const PRESET_SIZES: [(u32, u32, f32); 4] = [
    (1280, 1440, 30.0),
    (1440, 1616, 50.0),
    (1600, 1792, 70.0),
    (1824, 2048, 90.0),
];

/// The «Instrumento» controls of the lens (HUD-4) on a lens plate, laid out
/// like the Imagen screens: the preset as a stop scale under its big
/// readout, bitrate and render scale on rulers, the refresh rate and the
/// desktop resolution as bars. Uses the language of `ui`; for goldens and
/// click tests.
pub fn instrumento_controls(ui: &mut Ui<'_>, state: &mut InstrumentoState) {
    use crate::ui::{RulerScale, MODULE_HEAD, RULE, RULER, STOP_SCALE};
    let theme = *ui.theme();
    let bounds = ui.bounds();
    ui.plate(bounds, theme.background.with_alpha(235));
    let mut area = bounds.inset(theme.padding);
    let readout_h = 84.0;
    let gutter = theme.gap * 3.0;

    let module = area.take_top(RULE + MODULE_HEAD + readout_h + STOP_SCALE);
    let mut body = ui.module(module, ui.tr(TextId::QualityPreset), None);
    let (width, height, recommended) = PRESET_SIZES[state.preset.min(3)];
    let figure = format!("{width} × {height}");
    let readout = body.take_top(readout_h);
    ui.big_readout(readout, &figure, Some(ui.tr(TextId::PerEye)), Align::Start);
    let presets = [
        ui.tr(TextId::PresetLow),
        ui.tr(TextId::PresetMedium),
        ui.tr(TextId::PresetHigh),
        ui.tr(TextId::PresetUltra),
        ui.tr(TextId::PresetCustom),
    ];
    ui.stop_scale("preset", body, &presets, &mut state.preset);
    area.take_top(theme.gap * 2.0);

    let row = area.take_top(RULE + MODULE_HEAD + RULER);
    let [left, right] = row.columns::<2>(gutter);
    let value = format!("{:.0} Mbps", state.bitrate);
    let body = ui.module(left, ui.tr(TextId::Bitrate), Some(&value));
    let bitrate = RulerScale {
        min: 10.0,
        max: 200.0,
        step: 5.0,
        minor: 10.0,
        major: 50.0,
        reference: (state.preset < 4).then_some(recommended),
    };
    ui.ruler("bitrate", body, &mut state.bitrate, &bitrate);
    let value = format!("{:.0} %", state.render_scale);
    let body = ui.module(right, ui.tr(TextId::RenderScale), Some(&value));
    let scale = RulerScale {
        min: 50.0,
        max: 200.0,
        step: 10.0,
        minor: 10.0,
        major: 50.0,
        reference: Some(100.0),
    };
    ui.ruler("scale", body, &mut state.render_scale, &scale);
    area.take_top(theme.gap * 2.0);

    let [left, right] = area.columns::<2>(gutter);
    let mut body = ui.module(left, ui.tr(TextId::RefreshRate), None);
    let rates = ["72", "90", "120"];
    let readout = body.take_top(readout_h);
    let hz = rates[state.refresh.min(rates.len() - 1)];
    ui.big_readout(readout, hz, Some("Hz"), Align::Start);
    let scale = Rect::new(body.x, body.y, body.w, STOP_SCALE);
    ui.stop_scale("refresh", scale, &rates, &mut state.refresh);
    let body = ui.module(right, ui.tr(TextId::DesktopResolution), None);
    let sizes = [
        (ui.tr(TextId::DesktopResolutionNative), 1.0),
        ("900p", 0.5625),
        ("720p", 0.36),
        ("540p", 0.2025),
    ];
    ui.size_bars(
        "desktop",
        body.inset_xy(0.0, 8.0),
        &sizes,
        &mut state.desktop,
    );
}

/// Latency samples of the [`pulso_live`] sheet: 45 s of a calm stream
/// with a spike and a short cut, oldest first.
pub fn demo_latency_samples() -> Vec<Option<f32>> {
    (0..crate::ui::LATENCY_WINDOW)
        .map(|index| {
            let t = index as f32;
            if (52..56).contains(&index) {
                return None;
            }
            let spike = if (30..36).contains(&index) {
                (std::f32::consts::PI * (t - 30.0) / 6.0).sin() * 22.0
            } else {
                0.0
            };
            Some(36.0 + (t * 0.35).sin() * 3.0 + (t * 1.3).sin() * 0.8 + spike)
        })
        .collect()
}

/// Regions of the [`pulso_live`] sheet that change with the numbers: the
/// figures of the drops, the wave's plot, and the p95 line under it, not the
/// liquid, the captions or the plate around them.
pub fn pulso_live_regions(theme: &crate::Theme, bounds: Rect) -> Vec<Rect> {
    let (cluster, wave, line) = pulso_layout(theme, bounds);
    let mut regions = crate::ui::drop_cluster_figures(theme, cluster, 3);
    regions.push(crate::ui::latency_wave_plot(wave));
    regions.push(line);
    regions
}

/// Cluster, wave and caption line of [`pulso_live`].
fn pulso_layout(theme: &crate::Theme, bounds: Rect) -> (Rect, Rect, Rect) {
    let mut area = bounds.inset(theme.padding);
    area.h = PULSO_CLUSTER.1;
    let cluster = area.take_left(PULSO_CLUSTER.0);
    area.take_left(theme.gap * 2.0);
    let caption_h = 36.0;
    let wave_h = 280.0;
    let top = area.y + (area.h - wave_h - caption_h) * 0.5;
    let wave = Rect::new(area.x, top, area.w, wave_h);
    let line = Rect::new(wave.x + 8.0, wave.bottom() + 6.0, wave.w - 8.0, caption_h);
    (cluster, wave, line)
}

/// Size of the cluster in [`pulso_live`].
const PULSO_CLUSTER: (f32, f32) = (470.0, 440.0);

/// Pulso's live pieces (HUD-5) on a lens plate: the cluster of drops with
/// the latency and its satellites, and the wave of `samples` with the p95
/// under it. Uses the language of `ui`; for goldens and the repaint cost.
pub fn pulso_live(ui: &mut Ui<'_>, samples: &[Option<f32>]) {
    use crate::ui::{ClusterDrop, LATENCY_WINDOW};
    let theme = *ui.theme();
    let bounds = ui.bounds();
    ui.plate(bounds, theme.background.with_alpha(235));
    let (cluster, wave, line) = pulso_layout(&theme, bounds);
    let latest = samples.iter().rev().flatten().next().copied();
    let latency = latest.map_or_else(|| "-".to_owned(), |ms| format!("{ms:.0}"));
    ui.drop_cluster(
        cluster,
        ClusterDrop {
            value: &latency,
            caption: ui.tr(TextId::MsOfLatency),
        },
        &[
            ClusterDrop {
                value: "72",
                caption: ui.tr(TextId::FramesPerSecondShort),
            },
            ClusterDrop {
                value: "4.2 ms",
                caption: ui.tr(TextId::RoundTripShort),
            },
            ClusterDrop {
                value: "3",
                caption: ui.tr(TextId::LateShort),
            },
        ],
    );
    ui.latency_wave(wave, samples, LATENCY_WINDOW);
    let mut sorted: Vec<f32> = samples.iter().flatten().copied().collect();
    sorted.sort_by(f32::total_cmp);
    let p95 = sorted
        .get((sorted.len() * 95 / 100).min(sorted.len().saturating_sub(1)))
        .copied();
    let caption = match p95 {
        Some(p95) => format!("{} · p95 {p95:.0} ms", ui.tr(TextId::LastFortyFiveSeconds)),
        None => ui.tr(TextId::LastFortyFiveSeconds).to_owned(),
    };
    ui.label(line, TextRole::Dim, Align::Start, &caption);
}
