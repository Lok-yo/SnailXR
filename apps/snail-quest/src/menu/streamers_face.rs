//! Pictures of the «Streamers» bubble (RFC-0010 §5) and the thread that
//! paints them.
//!
//! The atlas holds the folded bubble (icon and status dots) and the
//! unfolded panel (clips and OBS mirror controls). [`PanelLayout`] places
//! every control once, for the painter and for the laser hit test alike. The
//! thread repaints only when the [`StreamersContent`] changes; the XR thread
//! never paints and never waits (`try_lock`).

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::JoinHandle;

use snail_openxr_client::OverlayImage;
use snail_protocol::{ClipCodec, CLIP_SECONDS_OPTIONS};
use snail_ui::{
    draw_icon, Appearance, Canvas, Color, Fonts, Icon, Language, Point, Rect, TextId, TextStyle,
    Weight,
};

/// Unfolded panel in atlas pixels (1280 px/m: 30 × 56.9 cm).
pub(crate) const PANEL_PX: (f32, f32) = (384.0, 728.0);
/// Folded bubble cell, below the panel.
pub(crate) const BUBBLE_CELL: Rect = Rect::new(0.0, 732.0, 120.0, 120.0);
/// Diameter the bubble content is drawn for inside its cell.
pub(crate) const BUBBLE_CONTENT: f32 = 112.0;
/// Atlas of the layer.
pub(crate) const ATLAS_SIZE: (u32, u32) = (384, 856);

/// Inset of the plate inside the liquid panel (the liquid shows as a rim).
const PLATE_INSET: f32 = 6.0;
const PAD: f32 = 22.0;

/// A control of the unfolded panel.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Control {
    /// Folds the panel back into the bubble.
    Fold,
    ClipsToggle,
    /// The clip length slider; the stop comes from the hit position.
    Length,
    Save,
    Quality(u8),
    Codec(u8),
    Mic,
    MirrorToggle,
    Resolution(u8),
    View(u8),
    /// Quest-local: Menu-button space drag on or off.
    SpaceDrag,
    Help,
}

/// What a laser point hits, with the slider stop when on the slider.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct ControlHit {
    pub control: Control,
    /// Slider stop under the point (`Control::Length` only).
    pub stop: Option<u8>,
}

/// Where everything is on the panel (panel pixels).
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct PanelLayout;

/// Row tops of the panel.
const HEADER: Rect = Rect::new(0.0, 0.0, PANEL_PX.0, 64.0);
const FOLD: Rect = Rect::new(PANEL_PX.0 - 64.0, 10.0, 48.0, 44.0);
const CLIPS_ROW: Rect = Rect::new(PAD, 68.0, PANEL_PX.0 - 2.0 * PAD, 40.0);
const CLIPS_INFO_Y: f32 = 126.0;
const LENGTH_LABEL_Y: f32 = 160.0;
const SLIDER: Rect = Rect::new(PAD + 6.0, 172.0, PANEL_PX.0 - 2.0 * PAD - 12.0, 36.0);
const SAVE: Rect = Rect::new(PAD, 216.0, PANEL_PX.0 - 2.0 * PAD, 48.0);
const SAVE_STATUS_Y: f32 = 290.0;
const QUALITY_ROW: Rect = Rect::new(PAD, 304.0, PANEL_PX.0 - 2.0 * PAD, 36.0);
const CODEC_ROW: Rect = Rect::new(PAD, 346.0, PANEL_PX.0 - 2.0 * PAD, 36.0);
const MIC_ROW: Rect = Rect::new(PAD, 388.0, PANEL_PX.0 - 2.0 * PAD, 36.0);
const DIVIDER_Y: f32 = 436.0;
const MIRROR_ROW: Rect = Rect::new(PAD, 446.0, PANEL_PX.0 - 2.0 * PAD, 40.0);
const MIRROR_INFO_Y: f32 = 506.0;
const RESOLUTION_ROW: Rect = Rect::new(PAD, 518.0, PANEL_PX.0 - 2.0 * PAD, 36.0);
const VIEW_ROW: Rect = Rect::new(PAD, 560.0, PANEL_PX.0 - 2.0 * PAD, 36.0);
const SPACE_DIVIDER_Y: f32 = 604.0;
const SPACE_ROW: Rect = Rect::new(PAD, 614.0, PANEL_PX.0 - 2.0 * PAD, 40.0);
const SPACE_INFO_Y: f32 = 672.0;
const HELP: Rect = Rect::new(PAD, 690.0, PANEL_PX.0 - 2.0 * PAD, 30.0);
/// Chips start here inside a row (the label is on the left).
const CHIPS_X: f32 = 136.0;
const TOGGLE_W: f32 = 64.0;

impl PanelLayout {
    fn toggle(row: Rect) -> Rect {
        Rect::new(
            row.x + row.w - TOGGLE_W,
            row.y + (row.h - 32.0) * 0.5,
            TOGGLE_W,
            32.0,
        )
    }

    fn chips(row: Rect, count: usize) -> impl Iterator<Item = Rect> {
        let gap = 6.0;
        let width = (row.x + row.w - CHIPS_X - gap * (count as f32 - 1.0)) / count as f32;
        (0..count).map(move |i| Rect::new(CHIPS_X + i as f32 * (width + gap), row.y, width, row.h))
    }

    fn slider_stop_x(stop: usize) -> f32 {
        let stops = CLIP_SECONDS_OPTIONS.len() - 1;
        SLIDER.x + SLIDER.w * stop as f32 / stops as f32
    }

    pub(crate) fn slider_stop_at_x(x_px: f32) -> u8 {
        let t = ((x_px - SLIDER.x) / SLIDER.w).clamp(0.0, 1.0);
        let stops = (CLIP_SECONDS_OPTIONS.len() - 1) as f32;
        (t * stops).round() as u8
    }

    /// The control at `point` (panel pixels), if any.
    pub(crate) fn hit(point: Point, help: bool) -> Option<ControlHit> {
        let inside = |r: Rect| {
            point.x >= r.x && point.x <= r.x + r.w && point.y >= r.y && point.y <= r.y + r.h
        };
        let plain = |control| {
            Some(ControlHit {
                control,
                stop: None,
            })
        };
        if inside(FOLD) || inside(Rect::new(0.0, 0.0, 210.0, HEADER.h)) {
            return plain(Control::Fold);
        }
        if inside(Self::toggle(CLIPS_ROW)) || inside(CLIPS_ROW) {
            return plain(Control::ClipsToggle);
        }
        let slider_zone = Rect::new(
            SLIDER.x - 14.0,
            SLIDER.y - 6.0,
            SLIDER.w + 28.0,
            SLIDER.h + 8.0,
        );
        if inside(slider_zone) {
            return Some(ControlHit {
                control: Control::Length,
                stop: Some(Self::slider_stop_at_x(point.x)),
            });
        }
        if inside(SAVE) {
            return plain(Control::Save);
        }
        for (row, count, make) in [
            (QUALITY_ROW, 3, Control::Quality as fn(u8) -> Control),
            (CODEC_ROW, 3, Control::Codec as fn(u8) -> Control),
            (RESOLUTION_ROW, 3, Control::Resolution as fn(u8) -> Control),
            (VIEW_ROW, 2, Control::View as fn(u8) -> Control),
        ] {
            if help && (row == RESOLUTION_ROW || row == VIEW_ROW) {
                continue;
            }
            for (i, chip) in Self::chips(row, count).enumerate() {
                if inside(chip) {
                    return plain(make(i as u8));
                }
            }
        }
        if inside(MIC_ROW) {
            return plain(Control::Mic);
        }
        if inside(MIRROR_ROW) {
            return plain(Control::MirrorToggle);
        }
        if inside(SPACE_ROW) {
            return plain(Control::SpaceDrag);
        }
        if inside(HELP) || (help && point.y > MIRROR_ROW.y + MIRROR_ROW.h) {
            return plain(Control::Help);
        }
        None
    }
}

/// Values of the Streamers settings as shown (with local edits applied).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct StreamersValues {
    pub clips: bool,
    /// Index into [`CLIP_SECONDS_OPTIONS`].
    pub seconds: u8,
    pub quality: u8,
    pub codec: u8,
    pub mic: bool,
    pub mirror: bool,
    pub resolution: u8,
    pub view: u8,
}

/// What the save button reports.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) enum SaveView {
    #[default]
    Idle,
    Saving,
    /// The last clip, in whole seconds.
    Saved(u32),
    Failed,
    Empty,
    Busy,
}

/// Live state from the PC.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct StatusView {
    pub recording: bool,
    pub paused: bool,
    pub obs_connected: bool,
    /// Whole frames per second delivered to OBS.
    pub mirror_fps: u16,
    /// Seconds held by the replay buffer.
    pub buffered_s: u32,
    /// Memory held by the replay buffer, in MB.
    pub ram_mb: u32,
}

/// Everything one picture of the bubble shows.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct StreamersContent {
    pub language: Language,
    pub values: StreamersValues,
    /// Clip codecs the PC can encode (`ClipCodec::bit`).
    pub codecs: u8,
    pub status: StatusView,
    pub save: SaveView,
    pub hover: Option<Control>,
    /// The OBS help replaces the mirror options.
    pub help: bool,
    /// Show estimated RAM while local length/quality edits are pending.
    pub estimate_ram: bool,
    /// Space drag switch (Quest-local setting).
    pub space_drag: bool,
    /// The PC negotiated `SPACE_DRAG_V1`; without it the row is dimmed.
    pub space_drag_available: bool,
}

impl StreamersContent {
    #[cfg(test)]
    pub(crate) fn sample() -> Self {
        Self {
            language: Language::Spanish,
            values: StreamersValues {
                clips: true,
                seconds: 3,
                quality: 1,
                codec: 0,
                mic: false,
                mirror: true,
                resolution: 1,
                view: 0,
            },
            codecs: ClipCodec::H264.bit() | ClipCodec::Hevc.bit(),
            status: StatusView {
                recording: true,
                paused: false,
                obs_connected: true,
                mirror_fps: 60,
                buffered_s: 30,
                ram_mb: 81,
            },
            save: SaveView::Saved(30),
            hover: Some(Control::Save),
            help: false,
            estimate_ram: false,
            space_drag: true,
            space_drag_available: true,
        }
    }
}

/// Estimated replay buffer memory for `seconds` at the quality preset, in MB
/// (shown before the PC reports it).
pub(crate) fn estimated_ram_mb(seconds: u32, quality: u8) -> u32 {
    let kbps = match quality {
        0 => 12_000,
        2 => 35_000,
        _ => 20_000,
    };
    let video = u64::from(seconds) * kbps * 1_000 / 8;
    let audio = u64::from(seconds) * 48_000 * 4;
    ((video + audio) / 1_000_000) as u32
}

struct Painter<'a> {
    canvas: Canvas,
    fonts: &'a mut Fonts,
    appearance: Appearance,
    language: Language,
}

impl Painter<'_> {
    fn text(&self, id: TextId) -> &'static str {
        id.text(self.language)
    }

    fn label(
        &mut self,
        text: &str,
        x: f32,
        baseline: f32,
        size: f32,
        weight: Weight,
        color: Color,
    ) -> f32 {
        let style = TextStyle::new(size, weight, color);
        self.fonts.draw(&mut self.canvas, style, x, baseline, text)
    }

    fn label_right(&mut self, text: &str, right: f32, baseline: f32, size: f32, color: Color) {
        let style = TextStyle::new(size, Weight::Medium, color);
        let width = self.fonts.measure(style, text);
        self.fonts
            .draw(&mut self.canvas, style, right - width, baseline, text);
    }

    fn centered(&mut self, text: &str, rect: Rect, size: f32, weight: Weight, color: Color) {
        let style = TextStyle::new(size, weight, color);
        let width = self.fonts.measure(style, text);
        let cap = self.fonts.line_metrics(style).cap_height;
        let baseline = (rect.y + (rect.h + cap) * 0.5).round();
        self.fonts.draw(
            &mut self.canvas,
            style,
            (rect.x + (rect.w - width) * 0.5).round(),
            baseline,
            text,
        );
    }

    fn baseline(row: Rect) -> f32 {
        (row.y + row.h * 0.5 + 6.0).round()
    }

    fn toggle(&mut self, row: Rect, on: bool, hovered: bool) {
        let theme = self.appearance.theme();
        let rect = PanelLayout::toggle(row);
        let track = if on {
            theme.liquid[1]
        } else if hovered {
            theme.surface_hover
        } else {
            theme.surface
        };
        self.canvas.fill_rounded_rect(rect, rect.h * 0.5, track);
        self.canvas
            .stroke_rounded_rect(rect, rect.h * 0.5, 2.0, theme.liquid_rim);
        let knob_x = if on {
            rect.x + rect.w - rect.h * 0.5
        } else {
            rect.x + rect.h * 0.5
        };
        let knob = if on { theme.liquid_ink } else { theme.text_dim };
        self.canvas.fill_circle(
            Point::new(knob_x, rect.y + rect.h * 0.5),
            rect.h * 0.5 - 5.0,
            knob,
        );
    }

    fn chips(
        &mut self,
        row: Rect,
        labels: &[&str],
        selected: u8,
        enabled: &[bool],
        hover: Option<u8>,
    ) {
        let theme = self.appearance.theme();
        for (i, chip) in PanelLayout::chips(row, labels.len()).enumerate() {
            let chosen = i == usize::from(selected);
            let unsupported = chosen && !enabled[i];
            let fill = if unsupported {
                theme.surface
            } else if chosen {
                theme.liquid[1]
            } else if hover == Some(i as u8) && enabled[i] {
                theme.surface_hover
            } else {
                theme.surface
            };
            self.canvas.fill_rounded_rect(chip, 12.0, fill);
            if chosen {
                let rim = if unsupported {
                    theme.warning
                } else {
                    theme.liquid_rim
                };
                self.canvas.stroke_rounded_rect(chip, 12.0, 2.0, rim);
            }
            let ink = if unsupported {
                theme.warning
            } else if chosen {
                theme.liquid_ink
            } else if enabled[i] {
                theme.text
            } else {
                theme.text_dim.with_alpha(128)
            };
            self.centered(labels[i], chip, 17.0, Weight::Bold, ink);
        }
    }
}

/// Paints the atlas: the panel at the top, the folded bubble below.
pub(crate) fn paint(
    fonts: &mut Fonts,
    appearance: Appearance,
    content: &StreamersContent,
) -> Canvas {
    let mut p = Painter {
        canvas: Canvas::new(ATLAS_SIZE.0, ATLAS_SIZE.1),
        fonts,
        appearance,
        language: content.language,
    };
    let theme = appearance.theme();
    let v = content.values;
    let hover = content.hover;
    let s = content.status;
    let right = PANEL_PX.0 - PAD;

    // Plate.
    let plate = Rect::new(
        PLATE_INSET,
        PLATE_INSET,
        PANEL_PX.0 - 2.0 * PLATE_INSET,
        PANEL_PX.1 - 2.0 * PLATE_INSET,
    );
    p.canvas
        .fill_rounded_rect(plate, 30.0, appearance.lens_plate());

    // Header: icon, title, fold.
    draw_icon(
        &mut p.canvas,
        Icon::Broadcast,
        Point::new(44.0, 34.0),
        28.0,
        theme.accent_ink,
    );
    p.label(
        p.text(TextId::Streamers),
        70.0,
        43.0,
        24.0,
        Weight::Bold,
        theme.text,
    );
    if hover == Some(Control::Fold) {
        p.canvas.fill_circle(
            Point::new(FOLD.x + FOLD.w * 0.5, FOLD.y + FOLD.h * 0.5),
            20.0,
            theme.surface_hover,
        );
    }
    draw_icon(
        &mut p.canvas,
        Icon::Close,
        Point::new(FOLD.x + FOLD.w * 0.5, FOLD.y + FOLD.h * 0.5),
        18.0,
        theme.text_dim,
    );

    // Clips.
    p.label(
        p.text(TextId::ClipsTitle),
        CLIPS_ROW.x,
        Painter::baseline(CLIPS_ROW),
        20.0,
        Weight::Bold,
        theme.text,
    );
    p.toggle(CLIPS_ROW, v.clips, hover == Some(Control::ClipsToggle));
    let seconds = CLIP_SECONDS_OPTIONS
        .get(usize::from(v.seconds))
        .copied()
        .unwrap_or(30);
    let ram = if s.recording && s.ram_mb > 0 && !content.estimate_ram {
        s.ram_mb
    } else {
        estimated_ram_mb(seconds, v.quality)
    };
    let info = format!(
        "{}: {ram} MB · {}",
        p.text(TextId::ClipRam),
        p.text(TextId::ClipFolder)
    );
    let ram_color = if seconds >= 120 {
        theme.warning
    } else {
        theme.text_dim
    };
    p.label(
        &info,
        CLIPS_ROW.x,
        CLIPS_INFO_Y,
        14.0,
        Weight::Medium,
        ram_color,
    );

    // Length slider: label, value, track, stops and knob.
    p.label(
        p.text(TextId::ClipLength),
        CLIPS_ROW.x,
        LENGTH_LABEL_Y,
        16.0,
        Weight::Medium,
        theme.text,
    );
    let length_text = length_label(seconds, p.language);
    let value = if seconds == 30 {
        format!("{length_text} · {}", p.text(TextId::ClipRecommended))
    } else {
        length_text
    };
    p.label_right(&value, right, LENGTH_LABEL_Y, 16.0, theme.accent_ink);
    let track_y = SLIDER.y + SLIDER.h * 0.5;
    let track = Rect::new(SLIDER.x, track_y - 4.0, SLIDER.w, 8.0);
    p.canvas.fill_rounded_rect(track, 4.0, theme.surface);
    let stop = usize::from(v.seconds).min(CLIP_SECONDS_OPTIONS.len() - 1);
    let knob_x = PanelLayout::slider_stop_x(stop);
    p.canvas.fill_rounded_rect(
        Rect::new(SLIDER.x, track_y - 4.0, knob_x - SLIDER.x, 8.0),
        4.0,
        theme.liquid[1],
    );
    for (stop, seconds) in CLIP_SECONDS_OPTIONS.iter().enumerate() {
        let x = PanelLayout::slider_stop_x(stop);
        let recommended = *seconds == 30;
        let radius = if recommended { 5.0 } else { 3.0 };
        let color = if recommended {
            theme.accent_ink
        } else {
            theme.text_dim
        };
        p.canvas.fill_circle(Point::new(x, track_y), radius, color);
    }
    let knob_radius = if hover == Some(Control::Length) {
        14.0
    } else {
        12.0
    };
    p.canvas
        .fill_circle(Point::new(knob_x, track_y), knob_radius, theme.liquid[0]);
    p.canvas.stroke_arc(
        Point::new(knob_x, track_y),
        knob_radius,
        2.0,
        0.0,
        1.0,
        theme.liquid_rim,
    );

    // Save button and its status.
    let save_enabled = v.clips;
    let save_fill = if !save_enabled {
        theme.surface
    } else if hover == Some(Control::Save) {
        theme.accent_hover
    } else {
        theme.accent
    };
    p.canvas.fill_rounded_rect(SAVE, SAVE.h * 0.5, save_fill);
    let save_ink = if save_enabled {
        theme.on_accent
    } else {
        theme.text_dim
    };
    let save_text = match content.save {
        SaveView::Saving => p.text(TextId::ClipSaving),
        _ => p.text(TextId::SaveClip),
    };
    let style = TextStyle::new(20.0, Weight::Bold, save_ink);
    let width = p.fonts.measure(style, save_text) + 34.0;
    let start = SAVE.x + (SAVE.w - width) * 0.5;
    draw_icon(
        &mut p.canvas,
        Icon::Clip,
        Point::new(start + 11.0, SAVE.y + SAVE.h * 0.5),
        22.0,
        save_ink,
    );
    p.label(
        save_text,
        start + 34.0,
        Painter::baseline(SAVE),
        20.0,
        Weight::Bold,
        save_ink,
    );
    let (status, status_color) = save_status(content, &p);
    p.label(
        &status,
        SAVE.x + 4.0,
        SAVE_STATUS_Y,
        14.0,
        Weight::Medium,
        status_color,
    );

    // Quality, codec, voice.
    let names = [
        p.text(TextId::QualityNormal),
        p.text(TextId::QualityHigh),
        p.text(TextId::QualityMax),
    ];
    p.label(
        p.text(TextId::ClipQuality),
        QUALITY_ROW.x,
        Painter::baseline(QUALITY_ROW),
        16.0,
        Weight::Medium,
        theme.text,
    );
    p.chips(
        QUALITY_ROW,
        &names,
        v.quality,
        &[true; 3],
        hover_index(hover, Control::Quality),
    );
    p.label(
        p.text(TextId::ClipCodec),
        CODEC_ROW.x,
        Painter::baseline(CODEC_ROW),
        16.0,
        Weight::Medium,
        theme.text,
    );
    let codec_enabled = ClipCodec::ALL.map(|codec| content.codecs & codec.bit() != 0);
    p.chips(
        CODEC_ROW,
        &["H.264", "HEVC", "AV1"],
        v.codec,
        &codec_enabled,
        hover_index(hover, Control::Codec),
    );
    p.label(
        p.text(TextId::ClipMic),
        MIC_ROW.x,
        Painter::baseline(MIC_ROW),
        16.0,
        Weight::Medium,
        theme.text,
    );
    p.toggle(MIC_ROW, v.mic, hover == Some(Control::Mic));

    // OBS mirror.
    p.canvas.fill_rect(
        Rect::new(PAD, DIVIDER_Y, PANEL_PX.0 - 2.0 * PAD, 2.0),
        theme.border,
    );
    p.label(
        p.text(TextId::MirrorTitle),
        MIRROR_ROW.x,
        Painter::baseline(MIRROR_ROW),
        20.0,
        Weight::Bold,
        theme.text,
    );
    p.toggle(MIRROR_ROW, v.mirror, hover == Some(Control::MirrorToggle));
    let (mirror_text, mirror_color) = if !v.mirror {
        (p.text(TextId::MirrorOffStatus).to_owned(), theme.text_dim)
    } else if s.obs_connected {
        (
            format!("{} · {} fps", p.text(TextId::MirrorConnected), s.mirror_fps),
            theme.accent_ink,
        )
    } else {
        (p.text(TextId::MirrorWaiting).to_owned(), theme.text_dim)
    };
    p.label(
        &mirror_text,
        MIRROR_ROW.x,
        MIRROR_INFO_Y,
        14.0,
        Weight::Medium,
        mirror_color,
    );
    if content.help {
        for (i, id) in [
            TextId::MirrorHelpStep1,
            TextId::MirrorHelpStep2,
            TextId::MirrorHelpStep3,
        ]
        .into_iter()
        .enumerate()
        {
            p.label(
                p.text(id),
                PAD,
                540.0 + i as f32 * 26.0,
                13.0,
                Weight::Medium,
                theme.text,
            );
        }
    } else {
        p.label(
            p.text(TextId::SpectatorResolution),
            RESOLUTION_ROW.x,
            Painter::baseline(RESOLUTION_ROW),
            16.0,
            Weight::Medium,
            theme.text,
        );
        p.chips(
            RESOLUTION_ROW,
            &["720p", "1080p", "1440p"],
            v.resolution,
            &[true; 3],
            hover_index(hover, Control::Resolution),
        );
        let views = ["16:9", p.text(TextId::ViewEye)];
        p.label(
            p.text(TextId::SpectatorView),
            VIEW_ROW.x,
            Painter::baseline(VIEW_ROW),
            16.0,
            Weight::Medium,
            theme.text,
        );
        p.chips(
            VIEW_ROW,
            &views,
            v.view,
            &[true; 2],
            hover_index(hover, Control::View),
        );
    }
    // Space drag (Quest-local).
    p.canvas.fill_rect(
        Rect::new(PAD, SPACE_DIVIDER_Y, PANEL_PX.0 - 2.0 * PAD, 2.0),
        theme.border,
    );
    let space_ink = if content.space_drag_available {
        theme.text
    } else {
        theme.text_dim
    };
    p.label(
        p.text(TextId::SpaceDragTitle),
        SPACE_ROW.x,
        Painter::baseline(SPACE_ROW),
        20.0,
        Weight::Bold,
        space_ink,
    );
    p.toggle(
        SPACE_ROW,
        content.space_drag && content.space_drag_available,
        hover == Some(Control::SpaceDrag) && content.space_drag_available,
    );
    let (space_text, space_color) = if content.space_drag_available {
        (p.text(TextId::SpaceDragHint), theme.text_dim)
    } else {
        (p.text(TextId::SpaceDragUnavailable), theme.warning)
    };
    p.label(
        space_text,
        SPACE_ROW.x,
        SPACE_INFO_Y,
        14.0,
        Weight::Medium,
        space_color,
    );
    let help_color = if hover == Some(Control::Help) {
        theme.text
    } else {
        theme.accent_ink
    };
    let help_text = if content.help {
        p.text(TextId::Back)
    } else {
        p.text(TextId::MirrorHelp)
    };
    p.label(
        help_text,
        HELP.x,
        HELP.y + 22.0,
        15.0,
        Weight::Bold,
        help_color,
    );

    // Folded bubble: icon and status dots.
    let center = Point::new(
        BUBBLE_CELL.x + BUBBLE_CELL.w * 0.5,
        BUBBLE_CELL.y + BUBBLE_CELL.h * 0.5,
    );
    draw_icon(
        &mut p.canvas,
        Icon::Broadcast,
        center,
        52.0,
        appearance.on_liquid(),
    );
    let dot = BUBBLE_CONTENT * 0.5 * 0.62;
    if v.clips && s.recording {
        p.canvas.fill_circle(
            Point::new(center.x + dot * 0.7, center.y - dot * 0.7),
            9.0,
            theme.danger,
        );
    }
    if v.mirror && s.obs_connected {
        p.canvas.fill_circle(
            Point::new(center.x + dot * 0.7, center.y + dot * 0.7),
            9.0,
            Color::hex(0x9b6bff),
        );
    }
    p.canvas
}

fn hover_index(hover: Option<Control>, family: fn(u8) -> Control) -> Option<u8> {
    (0..3).find(|&i| hover == Some(family(i)))
}

/// `30 s`, `1 min 30 s`, `5 min`.
fn length_label(seconds: u32, _language: Language) -> String {
    match (seconds / 60, seconds % 60) {
        (0, s) => format!("{s} s"),
        (m, 0) => format!("{m} min"),
        (m, s) => format!("{m} min {s} s"),
    }
}

fn save_status(content: &StreamersContent, p: &Painter<'_>) -> (String, Color) {
    let theme = p.appearance.theme();
    let s = content.status;
    match content.save {
        SaveView::Saved(seconds) => (
            format!(
                "{} · {}",
                p.text(TextId::ClipSaved),
                length_label(seconds, p.language)
            ),
            theme.accent_ink,
        ),
        SaveView::Failed => (p.text(TextId::ClipFailed).to_owned(), theme.danger),
        SaveView::Empty => (p.text(TextId::ClipEmpty).to_owned(), theme.warning),
        SaveView::Busy => (p.text(TextId::ClipBusy).to_owned(), theme.warning),
        SaveView::Saving => (p.text(TextId::ClipSaving).to_owned(), theme.text_dim),
        SaveView::Idle if !content.values.clips => {
            (p.text(TextId::ClipsOffStatus).to_owned(), theme.text_dim)
        }
        SaveView::Idle if s.paused => (p.text(TextId::ClipPaused).to_owned(), theme.text_dim),
        SaveView::Idle => (
            format!("{} · {} s", p.text(TextId::ClipRecording), s.buffered_s),
            theme.text_dim,
        ),
    }
}

// ------------------------------------------------------------------ Thread

/// The newest painted atlas.
#[derive(Clone)]
pub(crate) struct StreamersAtlas {
    pub image: Arc<OverlayImage>,
    pub appearance: Appearance,
}

struct State {
    atlas: Option<StreamersAtlas>,
    wanted: Option<(Appearance, StreamersContent)>,
    shutdown: bool,
}

struct Shared {
    state: Mutex<State>,
    wake: Condvar,
    revision: AtomicU64,
}

fn lock(shared: &Shared) -> MutexGuard<'_, State> {
    shared
        .state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Paints the bubble off the XR thread.
pub(crate) struct StreamersFaceThread {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
    last_sent: Option<(Appearance, StreamersContent)>,
}

impl StreamersFaceThread {
    pub(crate) fn spawn() -> std::io::Result<Self> {
        let shared = Arc::new(Shared {
            state: Mutex::new(State {
                atlas: None,
                wanted: None,
                shutdown: false,
            }),
            wake: Condvar::new(),
            revision: AtomicU64::new(0),
        });
        let thread_shared = shared.clone();
        let thread = std::thread::Builder::new()
            .name("snailxr-streamers".to_owned())
            .spawn(move || run(&thread_shared))?;
        Ok(Self {
            shared,
            thread: Some(thread),
            last_sent: None,
        })
    }

    /// Asks for a picture of `content`; cheap when nothing changed.
    pub(crate) fn show(&mut self, appearance: Appearance, content: StreamersContent) {
        let wanted = Some((appearance, content));
        if self.last_sent == wanted {
            return;
        }
        // Never wait on the XR thread: retry next frame if the painter holds it.
        if let Ok(mut state) = self.shared.state.try_lock() {
            state.wanted = wanted;
            self.last_sent = wanted;
            self.shared.wake.notify_one();
        }
    }

    /// Newest atlas only if its revision is greater than `seen`.
    pub(crate) fn latest_since(&self, seen: u64) -> Option<StreamersAtlas> {
        if self.shared.revision.load(Ordering::Acquire) <= seen {
            return None;
        }
        self.shared.state.try_lock().ok()?.atlas.clone()
    }
}

impl Drop for StreamersFaceThread {
    fn drop(&mut self) {
        lock(&self.shared).shutdown = true;
        self.shared.wake.notify_one();
        if let Some(thread) = self.thread.take() {
            if thread.join().is_err() {
                log::error!("SnailXR streamers thread panicked");
            }
        }
    }
}

fn run(shared: &Shared) {
    let mut fonts: Option<(Appearance, Fonts)> = None;
    let mut painted: Option<(Appearance, StreamersContent)> = None;
    let mut revision = 0_u64;
    loop {
        let wanted = {
            let mut state = lock(shared);
            loop {
                if state.shutdown {
                    return;
                }
                if state.wanted.is_some() && state.wanted != painted {
                    break state.wanted;
                }
                state = shared
                    .wake
                    .wait(state)
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
            }
        };
        let Some((appearance, content)) = wanted else {
            continue;
        };
        if fonts.as_ref().is_none_or(|(a, _)| *a != appearance) {
            match Fonts::with_set(appearance.font_category().set()) {
                Ok(next) => fonts = Some((appearance, next)),
                Err(error) => {
                    log::error!("SnailXR streamers bubble disabled: fonts failed: {error}");
                    return;
                }
            }
        }
        let Some((_, fonts)) = fonts.as_mut() else {
            return;
        };
        let canvas = paint(fonts, appearance, &content);
        revision += 1;
        let image = Arc::new(OverlayImage {
            width: ATLAS_SIZE.0,
            height: ATLAS_SIZE.1,
            revision,
            rgba: canvas.as_bytes().to_vec(),
        });
        lock(shared).atlas = Some(StreamersAtlas { image, appearance });
        shared.revision.store(revision, Ordering::Release);
        painted = wanted;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layout_hits_every_control() {
        let at = |x, y| PanelLayout::hit(Point::new(x, y), false).map(|h| h.control);
        assert_eq!(at(FOLD.x + 10.0, FOLD.y + 10.0), Some(Control::Fold));
        assert_eq!(at(330.0, 88.0), Some(Control::ClipsToggle));
        assert_eq!(at(SAVE.x + 100.0, SAVE.y + 20.0), Some(Control::Save));
        assert_eq!(at(355.0, QUALITY_ROW.y + 10.0), Some(Control::Quality(2)));
        assert_eq!(
            at(CHIPS_X + 5.0, CODEC_ROW.y + 10.0),
            Some(Control::Codec(0))
        );
        assert_eq!(at(200.0, MIC_ROW.y + 10.0), Some(Control::Mic));
        assert_eq!(at(200.0, MIRROR_ROW.y + 10.0), Some(Control::MirrorToggle));
        assert_eq!(
            at(CHIPS_X + 5.0, RESOLUTION_ROW.y + 10.0),
            Some(Control::Resolution(0))
        );
        assert_eq!(at(355.0, VIEW_ROW.y + 10.0), Some(Control::View(1)));
        assert_eq!(at(200.0, SPACE_ROW.y + 10.0), Some(Control::SpaceDrag));
        assert_eq!(at(60.0, HELP.y + 10.0), Some(Control::Help));
        // Help shown: the whole lower part goes back.
        assert_eq!(
            PanelLayout::hit(Point::new(200.0, RESOLUTION_ROW.y + 5.0), true).map(|h| h.control),
            Some(Control::Help)
        );
        // ... except the space drag row, which stays reachable.
        assert_eq!(
            PanelLayout::hit(Point::new(200.0, SPACE_ROW.y + 5.0), true).map(|h| h.control),
            Some(Control::SpaceDrag)
        );
    }

    #[test]
    fn slider_maps_to_stops_and_marks_thirty_seconds() {
        let hit = |x| PanelLayout::hit(Point::new(x, SLIDER.y + 18.0), false).unwrap();
        assert_eq!(hit(SLIDER.x - 10.0).stop, Some(0));
        assert_eq!(hit(SLIDER.x + SLIDER.w + 10.0).stop, Some(10));
        let thirty = PanelLayout::slider_stop_x(3);
        assert_eq!(hit(thirty + 2.0).stop, Some(3));
        assert_eq!(CLIP_SECONDS_OPTIONS[3], 30);
    }

    #[test]
    fn ram_estimate_matches_the_plan() {
        assert_eq!(estimated_ram_mb(30, 1), 80);
        assert_eq!(estimated_ram_mb(300, 1), 807);
        assert_eq!(length_label(90, Language::Spanish), "1 min 30 s");
        assert_eq!(length_label(300, Language::English), "5 min");
    }

    /// `SNAILXR_STREAMERS_PREVIEW=dir` writes the atlas as PPM to look at.
    #[test]
    fn atlas_paints_in_every_appearance() {
        for appearance in Appearance::ALL {
            let mut fonts = Fonts::with_set(appearance.font_category().set()).unwrap();
            let canvas = paint(&mut fonts, appearance, &StreamersContent::sample());
            assert_eq!((canvas.width(), canvas.height()), ATLAS_SIZE);
            if let Some(dir) = std::env::var_os("SNAILXR_STREAMERS_PREVIEW") {
                let path =
                    std::path::Path::new(&dir).join(format!("streamers_{}.ppm", appearance.key()));
                std::fs::write(path, snail_ui::encode_ppm(&canvas, Color::hex(0x202020))).unwrap();
            }
        }
    }

    #[test]
    fn space_drag_labels_fit_in_every_appearance_and_language() {
        let title_room = PANEL_PX.0 - 2.0 * PAD - TOGGLE_W - 12.0;
        let info_room = PANEL_PX.0 - 2.0 * PAD;
        for appearance in Appearance::ALL {
            let mut fonts = Fonts::with_set(appearance.font_category().set()).unwrap();
            let title_style = TextStyle::new(20.0, Weight::Bold, Color::WHITE);
            let info_style = TextStyle::new(14.0, Weight::Medium, Color::WHITE);
            for language in [Language::English, Language::Spanish] {
                let title = TextId::SpaceDragTitle.text(language);
                let title_w = fonts.measure(title_style, title);
                assert!(
                    title_w <= title_room,
                    "{language:?} {appearance:?} title '{title}' width {title_w} > {title_room}"
                );
                for id in [TextId::SpaceDragHint, TextId::SpaceDragUnavailable] {
                    let text = id.text(language);
                    let w = fonts.measure(info_style, text);
                    assert!(
                        w <= info_room,
                        "{language:?} {appearance:?} {id:?} '{text}' width {w} > {info_room}"
                    );
                }
            }
        }
    }
}
