//! Immediate-mode widgets with a two-pass frame and a dirty flag.
//!
//! [`Panel::frame`] first runs the screen's build closure in an **interact**
//! pass: widgets hit-test the pointer, react to press/release edges and
//! mutate the values they were given. Only if something visible changed
//! (hover, press, a value, scrolling, or [`Panel::invalidate`]) does it run
//! the closure again in a **paint** pass that rasterizes into the canvas.
//! With the menu idle, a frame costs one cheap closure call and no pixels.
//!
//! The build closure therefore runs zero, one or two times per frame and
//! must be a pure description of the screen: act on the returned
//! [`Response`]s (`clicked`, `changed`), which are only reported in the
//! interact pass, never in the paint pass.

use std::collections::BTreeMap;

use crate::appearance::Appearance;
use crate::canvas::goo::{GooField, GooShape};
use crate::canvas::Canvas;
use crate::color::Color;
use crate::fonts::{Align, Fonts, TextStyle};
use crate::geom::{Point, Rect};
use crate::i18n::{Language, TextId};
use crate::icons::{draw_icon, Icon};
use crate::motion::{Spring, SpringParams};
use crate::theme::{TextRole, Theme};
use crate::ttf::FontError;

mod gota;
pub use gota::{Pill, DROP_TOGGLE, SLIDER_READOUT};
mod instrumento;
pub use instrumento::{RulerScale, RULER, STOP_SCALE};
mod pulso;
pub use pulso::{drop_cluster_figures, latency_wave_plot, ClusterDrop, LATENCY_WINDOW};

/// Thickness of the lens rules ([`Ui::rule`], [`Ui::module`]): 1 px lines
/// shimmer in the headset.
pub const RULE: f32 = 2.0;
/// Height of a [`Ui::field_row`] that fits a label, its help line and a
/// 56 px control with air around it.
pub const FIELD_ROW: f32 = 76.0;
/// Label and help lines of a [`Ui::field_row`].
const FIELD_LABEL: f32 = 32.0;
const FIELD_HELP: f32 = 26.0;
/// Title line of a [`Ui::module`], under its rule.
pub const MODULE_HEAD: f32 = 48.0;
/// Diameter of the dot of [`Ui::status_line`].
const STATUS_DOT: f32 = 10.0;
/// More separate regions than this are painted as one.
const MAX_REGIONS: usize = 8;
/// A flow closer than this to its target, in pixels, has arrived.
const FLOW_TOLERANCE: f32 = 0.5;
/// Length of [`Ui::cross_fade`].
pub const FADE_SECONDS: f32 = 0.18;

/// Stable widget identity: hash of a key and the enclosing id scopes.
pub type WidgetId = u64;

/// Pointer state in panel pixels for one frame.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct PointerInput {
    /// Where the laser hits the panel, `None` when it misses.
    pub position: Option<Point>,
    /// Trigger held.
    pub primary: bool,
    /// Scroll since the last frame, in rows (positive = content moves up).
    pub scroll: f32,
}

/// What happened to a widget this frame.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Response {
    pub hovered: bool,
    /// Pressed and not yet released.
    pub pressed: bool,
    /// Released over the widget it was pressed on (interact pass only).
    pub clicked: bool,
    /// The widget changed the value it was given (interact pass only).
    pub changed: bool,
}

/// Interaction memory kept between frames.
#[derive(Clone, Debug, Default)]
pub struct UiState {
    hot: Option<WidgetId>,
    active: Option<WidgetId>,
    previous_primary: bool,
    scroll: BTreeMap<WidgetId, f32>,
    /// The flowing part of each widget that has one ([`Ui::flow`]).
    flows: BTreeMap<WidgetId, Flow>,
    /// Regions of the flows still moving, gathered in the interact pass.
    moving: Vec<Rect>,
    /// A [`Ui::cross_fade`] asked for in the interact pass.
    fade_request: Option<(Rect, Color)>,
}

/// A coordinate that flows to its target on a [`SpringParams::FLOW`].
#[derive(Clone, Copy, Debug)]
struct Flow {
    spring: Spring,
    /// Built this frame; flows of widgets no longer built are dropped.
    seen: bool,
    /// Moving in the last interact pass.
    moving: bool,
}

/// A region showing its old pixels mixed into its new ones.
#[derive(Clone, Debug)]
struct Fade {
    rect: Rect,
    from: Vec<[u8; 4]>,
    /// Premultiplied color of the plate alone, which the old pixels fade to
    /// before the new ones fade in.
    through: [u8; 4],
    /// The region as painted, without the mix.
    to: Option<Vec<[u8; 4]>>,
    start: f64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Pass {
    Interact,
    Paint,
}

/// One list row.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ListItem<'a> {
    pub title: &'a str,
    pub subtitle: Option<&'a str>,
}

/// Toast severity.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ToastKind {
    Info,
    Warning,
    Error,
}

/// The drawing and interaction context handed to a screen's build closure.
pub struct Ui<'a> {
    pass: Pass,
    canvas: &'a mut Canvas,
    fonts: &'a mut Fonts,
    theme: &'a Theme,
    language: Language,
    state: &'a mut UiState,
    input: PointerInput,
    pressed_edge: bool,
    released_edge: bool,
    next_hot: Option<WidgetId>,
    scopes: &'a mut Vec<WidgetId>,
    changed: bool,
    /// Seconds on the panel's clock ([`Panel::set_time`]).
    now: f64,
    reduce_motion: bool,
}

impl<'a> Ui<'a> {
    pub fn theme(&self) -> &Theme {
        self.theme
    }

    pub fn language(&self) -> Language {
        self.language
    }

    /// Translated text for the current language.
    pub fn tr(&self, id: TextId) -> &'static str {
        id.text(self.language)
    }

    /// True during the pass that writes pixels.
    pub fn is_painting(&self) -> bool {
        self.pass == Pass::Paint
    }

    /// Where the flowing part of widget `id` is now (a pixel coordinate) on
    /// its way to `target`, and its speed in px/s (HUD-9). A widget seen for
    /// the first time starts at its target, and with reduced motion it
    /// jumps there. While it moves, `region` is repainted every frame and
    /// [`Panel::animating`] holds.
    pub(crate) fn flow(&mut self, id: WidgetId, target: f32, region: Rect) -> (f32, f32) {
        let now = self.now;
        let flow = self.state.flows.entry(id).or_insert(Flow {
            spring: Spring::at_rest(SpringParams::FLOW, target),
            seen: false,
            moving: false,
        });
        if self.reduce_motion {
            flow.spring.snap(target);
        } else {
            flow.spring.set_target(target, now);
        }
        let settled = flow.spring.is_settled(now, FLOW_TOLERANCE);
        if settled && flow.spring.value(now) != target {
            flow.spring.snap(target);
        }
        let sample = flow.spring.sample(now);
        if self.pass == Pass::Interact {
            flow.seen = true;
            // The frame it arrives repaints too, to land on the pixel.
            let repaint = !settled || flow.moving;
            flow.moving = !settled;
            if repaint {
                self.state.moving.push(region);
            }
        } else {
            // A target changed during the paint pass (e.g. a preset or reset
            // later in the build closure) must still keep the panel animating.
            flow.moving |= !settled;
        }
        sample
    }

    /// Fades `rect` from what it shows now to what this frame paints in it
    /// over [`FADE_SECONDS`]: first the old pixels fade to `through` (the
    /// plate under them), then the new ones come in, so two pages never mix
    /// (the lens sub-tabs, HUD-9). Call it where a `changed` response is
    /// handled, in the interact pass.
    pub fn cross_fade(&mut self, rect: Rect, through: Color) {
        if self.pass == Pass::Interact && !rect.is_empty() {
            self.state.fade_request = Some((rect, through));
            self.changed = true;
        }
    }

    /// Whole panel rectangle.
    pub fn bounds(&self) -> Rect {
        self.canvas.bounds()
    }

    /// Requests a repaint after this interact pass (e.g. app state changed).
    pub fn request_repaint(&mut self) {
        self.changed = true;
    }

    /// Identity of `key` within the current scopes.
    pub fn id(&self, key: &str) -> WidgetId {
        let parent = self.scopes.last().copied().unwrap_or(FNV_OFFSET);
        fnv1a(parent, key.as_bytes())
    }

    /// Identity of a decimal `index` within the current scopes, without heap
    /// allocation (same hash as `self.id(&index.to_string())`).
    fn id_index(&self, mut index: usize) -> WidgetId {
        let mut buf = [0u8; 20];
        let mut pos = buf.len();
        loop {
            pos -= 1;
            buf[pos] = b'0' + (index % 10) as u8;
            index /= 10;
            if index == 0 {
                break;
            }
        }
        let parent = self.scopes.last().copied().unwrap_or(FNV_OFFSET);
        fnv1a(parent, &buf[pos..])
    }

    /// Runs `body` with ids scoped under `key` (for repeated widgets).
    pub fn scope<R>(&mut self, key: &str, body: impl FnOnce(&mut Self) -> R) -> R {
        let id = self.id(key);
        self.scopes.push(id);
        let result = body(self);
        self.scopes.pop();
        result
    }

    fn clip_contains(&self, point: Point) -> bool {
        self.canvas.clip().contains(point)
    }

    /// Hit-test and press/click bookkeeping shared by every widget.
    fn interact(&mut self, id: WidgetId, rect: Rect) -> Response {
        let hovered = self
            .input
            .position
            .is_some_and(|point| rect.contains(point) && self.clip_contains(point));
        if hovered {
            self.next_hot = Some(id);
        }
        let mut response = Response {
            hovered,
            ..Response::default()
        };
        if self.pass == Pass::Interact {
            if self.pressed_edge && hovered && self.state.active.is_none() {
                self.state.active = Some(id);
            }
            if self.released_edge && self.state.active == Some(id) && hovered {
                response.clicked = true;
                self.changed = true;
            }
        }
        response.pressed = self.state.active == Some(id) && self.input.primary;
        response
    }

    fn fill(&mut self, rect: Rect, radius: f32, color: Color) {
        if self.is_painting() {
            self.canvas.fill_rounded_rect(rect, radius, color);
        }
    }

    fn text(&mut self, rect: Rect, style: TextStyle, align: Align, text: &str) {
        if self.is_painting() {
            self.fonts.draw_in(self.canvas, style, rect, align, text);
        }
    }

    fn surface_color(&self, response: Response) -> Color {
        if response.pressed {
            self.theme.surface_active
        } else if response.hovered {
            self.theme.surface_hover
        } else {
            self.theme.surface
        }
    }

    /// Clears the panel to the theme background with rounded corners.
    pub fn background(&mut self) {
        if self.is_painting() {
            self.canvas.clear(Color::TRANSPARENT);
            let bounds = self.canvas.bounds();
            self.canvas
                .fill_rounded_rect(bounds, self.theme.radius * 1.5, self.theme.background);
        }
    }

    /// Clears the panel to transparent and paints a rounded `color` plate
    /// over `rect` only: the lens screen of the «Rocío» menu, laid over the
    /// liquid lens of its «Gota» layer.
    pub fn plate(&mut self, rect: Rect, color: Color) {
        if self.is_painting() {
            self.canvas.clear(Color::TRANSPARENT);
            self.canvas
                .fill_rounded_rect(rect, self.theme.radius * 1.5, color);
        }
    }

    /// Filled card behind a group of widgets.
    pub fn card(&mut self, rect: Rect) {
        let color = self.theme.surface.with_alpha(160);
        self.fill(rect, self.theme.radius, color);
    }

    /// Thin horizontal separator.
    pub fn separator(&mut self, rect: Rect) {
        let line = Rect::new(rect.x, rect.center().y.round(), rect.w, 1.0);
        let color = self.theme.border;
        self.fill(line, 0.0, color);
    }

    /// 2-px horizontal rule across `rect` at its vertical center: the lens
    /// groups with rules instead of cards, and 1 px lines shimmer in the
    /// headset.
    pub fn rule(&mut self, rect: Rect) {
        let line = Rect::new(rect.x, (rect.center().y - 1.0).round(), rect.w, RULE);
        let color = self.theme.border;
        self.fill(line, 0.0, color);
    }

    /// Status sentence: a dot in `tone` and the text in the dim color, so
    /// the color says how it is and the words say what (lens header).
    pub fn status_line(&mut self, rect: Rect, tone: Color, text: &str) {
        let style = self.theme.text_style(TextRole::Small);
        let dot = STATUS_DOT;
        let center = Point::new(rect.x + dot * 0.5, rect.center().y);
        let dot_rect = Rect::new(center.x - dot * 0.5, center.y - dot * 0.5, dot, dot);
        self.fill(dot_rect, dot * 0.5, tone);
        let text_rect = Rect::new(
            rect.x + dot + 10.0,
            rect.y,
            (rect.w - dot - 10.0).max(0.0),
            rect.h,
        );
        let style = TextStyle {
            color: self.theme.text_dim,
            ..style
        };
        self.text(text_rect, style, Align::Start, text);
    }

    /// One setting of a «Gota» screen: the label on the left with an
    /// optional dim help line under it, and the control on the right.
    /// Returns the control's rect (`control_width` wide, full row height).
    pub fn field_row(
        &mut self,
        rect: Rect,
        label: &str,
        help: Option<&str>,
        control_width: f32,
    ) -> Rect {
        let mut text = rect;
        let control = text.take_right(control_width.min(rect.w));
        text.take_right(self.theme.gap * 2.0);
        match help {
            Some(help) => {
                let block = FIELD_LABEL + FIELD_HELP;
                let mut lines = Rect::new(text.x, rect.center().y - block * 0.5, text.w, block);
                let label_rect = lines.take_top(FIELD_LABEL);
                self.label(label_rect, TextRole::Body, Align::Start, label);
                self.label(lines, TextRole::Dim, Align::Start, help);
            }
            None => self.label(text, TextRole::Body, Align::Start, label),
        }
        control
    }

    /// One «Instrumento» module of the Imagen screens: a 2-px rule on top,
    /// the title as an eyebrow on the left and the current value on the
    /// right. Returns the body under that line.
    pub fn module(&mut self, rect: Rect, title: &str, readout: Option<&str>) -> Rect {
        let mut body = rect;
        let top = body.take_top(RULE);
        let color = self.theme.border;
        self.fill(top, 0.0, color);
        let mut head = body.take_top(MODULE_HEAD);
        if !self.is_painting() {
            return body;
        }
        let eyebrow = self.theme.text_style(TextRole::Eyebrow);
        if let Some(readout) = readout {
            let style = self.theme.text_style(TextRole::Value);
            let width = self.fonts.measure(style, readout);
            let value = head.take_right(width.min(head.w * 0.5));
            self.text(value, style, Align::End, readout);
            head.take_right(self.theme.gap);
            // Same baseline as the readout: text is centered on its cap
            // height, so the smaller eyebrow moves down by half the gap.
            let value_cap = self.fonts.line_metrics(style).cap_height;
            let eyebrow_cap = self.fonts.line_metrics(eyebrow).cap_height;
            head = head.translate(0.0, (value_cap - eyebrow_cap) * 0.5);
        }
        self.text(head, eyebrow, Align::Start, title);
        body
    }

    /// A short note at the right of the title line of the [`Ui::module`]
    /// drawn over `rect` («Restarts the stream», «On reopen»), for modules
    /// without a readout. The text is in `color`, after a dot in `dot`
    /// when it warns.
    pub fn module_note(&mut self, rect: Rect, text: &str, color: Color, dot: Option<Color>) {
        if !self.is_painting() {
            return;
        }
        let style = TextStyle {
            color,
            ..self.theme.text_style(TextRole::Small)
        };
        // Same baseline as the eyebrow on the left (see `module`).
        let eyebrow = self.theme.text_style(TextRole::Eyebrow);
        let small_cap = self.fonts.line_metrics(style).cap_height;
        let eyebrow_cap = self.fonts.line_metrics(eyebrow).cap_height;
        let head = Rect::new(rect.x, rect.y + RULE, rect.w, MODULE_HEAD)
            .translate(0.0, (eyebrow_cap - small_cap) * 0.5);
        self.text(head, style, Align::End, text);
        if let Some(dot) = dot {
            let width = self.fonts.measure(style, text).min(head.w);
            let center = Point::new(
                head.right() - width - 10.0 - STATUS_DOT * 0.5,
                rect.y + RULE + MODULE_HEAD * 0.5,
            );
            let r = STATUS_DOT * 0.5;
            let dot_rect = Rect::new(center.x - r, center.y - r, STATUS_DOT, STATUS_DOT);
            self.fill(dot_rect, r, dot);
        }
    }

    pub fn label(&mut self, rect: Rect, role: TextRole, align: Align, text: &str) {
        let style = self.theme.text_style(role);
        self.text(rect, style, align, text);
    }

    /// Label with an explicit color (status lines, warnings).
    pub fn label_colored(&mut self, rect: Rect, role: TextRole, color: Color, text: &str) {
        let style = TextStyle {
            color,
            ..self.theme.text_style(role)
        };
        self.text(rect, style, Align::Start, text);
    }

    pub fn button(&mut self, key: &str, rect: Rect, text: &str) -> Response {
        let id = self.id(key);
        let response = self.interact(id, rect);
        let fill = self.surface_color(response);
        self.fill(rect, self.theme.small_radius, fill);
        let style = self.theme.text_style(TextRole::Body);
        self.text(rect.inset_xy(12.0, 0.0), style, Align::Center, text);
        response
    }

    /// Accent-colored call to action.
    pub fn primary_button(&mut self, key: &str, rect: Rect, text: &str) -> Response {
        let id = self.id(key);
        let response = self.interact(id, rect);
        let fill = if response.hovered || response.pressed {
            self.theme.accent_hover
        } else {
            self.theme.accent
        };
        self.fill(rect, self.theme.small_radius, fill);
        let style = TextStyle {
            color: self.theme.on_accent,
            ..self.theme.text_style(TextRole::BodyStrong)
        };
        self.text(rect.inset_xy(12.0, 0.0), style, Align::Center, text);
        response
    }

    /// Surface button showing a drawn icon.
    pub fn icon_button(&mut self, key: &str, rect: Rect, icon: Icon) -> Response {
        let id = self.id(key);
        let response = self.interact(id, rect);
        let fill = self.surface_color(response);
        self.fill(rect, self.theme.small_radius, fill);
        if self.is_painting() {
            let size = rect.h.min(rect.w) * 0.4;
            let color = self.theme.text;
            draw_icon(self.canvas, icon, rect.center(), size, color);
        }
        response
    }

    /// Round ✕ button (drawn, no glyph needed).
    pub fn close_button(&mut self, key: &str, rect: Rect) -> Response {
        let id = self.id(key);
        let response = self.interact(id, rect);
        if self.is_painting() {
            let fill = self.surface_color(response);
            let center = rect.center();
            let radius = rect.w.min(rect.h) * 0.5;
            self.canvas.fill_circle(center, radius, fill);
            let color = self.theme.text;
            draw_icon(self.canvas, Icon::Close, center, radius * 0.9, color);
        }
        response
    }

    /// Label on the left, switch on the right; the whole row is clickable.
    pub fn toggle(&mut self, key: &str, rect: Rect, label: &str, value: &mut bool) -> Response {
        let id = self.id(key);
        let mut response = self.interact(id, rect);
        if response.clicked {
            *value = !*value;
            response.changed = true;
        }
        if response.hovered {
            let color = self.theme.surface_hover.with_alpha(120);
            self.fill(rect, self.theme.small_radius, color);
        }
        let mut row = rect.inset_xy(16.0, 0.0);
        let switch_area = row.take_right(76.0);
        let style = self.theme.text_style(TextRole::Body);
        self.text(row, style, Align::Start, label);
        if self.is_painting() {
            let track = Rect::new(switch_area.x, switch_area.center().y - 18.0, 76.0, 36.0);
            let (track_color, knob_x) = if *value {
                (self.theme.accent, track.right() - 18.0)
            } else {
                (self.theme.border, track.x + 18.0)
            };
            self.canvas.fill_rounded_rect(track, 18.0, track_color);
            self.canvas
                .fill_circle(Point::new(knob_x, track.center().y), 13.0, self.theme.text);
        }
        response
    }

    /// Horizontal slider with a label and a caller-formatted value text.
    /// The value snaps to `step` (if > 0) and is clamped to `[min, max]`.
    #[allow(clippy::too_many_arguments)]
    pub fn slider(
        &mut self,
        key: &str,
        rect: Rect,
        label: &str,
        value_text: &str,
        value: &mut f32,
        min: f32,
        max: f32,
        step: f32,
    ) -> Response {
        let id = self.id(key);
        let mut area = rect.inset_xy(16.0, 0.0);
        let header = area.take_top(rect.h * 0.5);
        let track_area = area;
        let mut response = self.interact(id, rect);
        let track = Rect::new(track_area.x, track_area.center().y - 4.0, track_area.w, 8.0);
        if self.pass == Pass::Interact
            && self.state.active == Some(id)
            && self.input.primary
            && max > min
        {
            if let Some(point) = self.input.position {
                let t = ((point.x - track.x) / track.w.max(1.0)).clamp(0.0, 1.0);
                let mut next = min + (max - min) * t;
                if step > 0.0 {
                    next = min + ((next - min) / step).round() * step;
                }
                next = next.clamp(min, max);
                if next != *value {
                    *value = next;
                    response.changed = true;
                    self.changed = true;
                }
            }
        }
        let style = self.theme.text_style(TextRole::Body);
        self.text(header, style, Align::Start, label);
        let dim = self.theme.text_style(TextRole::Small);
        self.text(header, dim, Align::End, value_text);
        if self.is_painting() {
            let t = if max > min {
                ((*value - min) / (max - min)).clamp(0.0, 1.0)
            } else {
                0.0
            };
            self.canvas.fill_rounded_rect(track, 4.0, self.theme.border);
            let filled = Rect::new(track.x, track.y, track.w * t, track.h);
            self.canvas
                .fill_rounded_rect(filled, 4.0, self.theme.accent);
            let knob = Point::new(track.x + track.w * t, track.center().y);
            let radius = if response.pressed || response.hovered {
                15.0
            } else {
                13.0
            };
            self.canvas.fill_circle(knob, radius, self.theme.text);
        }
        response
    }

    /// Mutually exclusive options in one pill.
    pub fn segmented(
        &mut self,
        key: &str,
        rect: Rect,
        options: &[&str],
        selected: &mut usize,
    ) -> Response {
        let mut total = Response::default();
        if options.is_empty() {
            return total;
        }
        self.fill(rect, self.theme.small_radius, self.theme.surface);
        let width = rect.w / options.len() as f32;
        self.scope(key, |ui| {
            for (index, option) in options.iter().enumerate() {
                let cell = Rect::new(rect.x + width * index as f32, rect.y, width, rect.h);
                let id = ui.id_index(index);
                let response = ui.interact(id, cell);
                if response.clicked && *selected != index {
                    *selected = index;
                    total.changed = true;
                }
                total.hovered |= response.hovered;
                total.clicked |= response.clicked;
                let inner = cell.inset(4.0);
                let style = if *selected == index {
                    ui.fill(inner, ui.theme.small_radius - 3.0, ui.theme.accent);
                    TextStyle {
                        color: ui.theme.on_accent,
                        ..ui.theme.text_style(TextRole::BodyStrong)
                    }
                } else {
                    if response.hovered {
                        ui.fill(inner, ui.theme.small_radius - 3.0, ui.theme.surface_hover);
                    }
                    ui.theme.text_style(TextRole::Body)
                };
                ui.text(inner.inset_xy(6.0, 0.0), style, Align::Center, option);
            }
        });
        total
    }

    /// The appearances of [`Appearance::ALL`] side by side, each a liquid
    /// drop in its own style over its name; `selected` indexes that list.
    pub fn appearance_picker(&mut self, key: &str, rect: Rect, selected: &mut usize) -> Response {
        let mut total = Response::default();
        let count = Appearance::ALL.len();
        let gap = self.theme.gap;
        let width = (rect.w - gap * (count - 1) as f32) / count as f32;
        self.scope(key, |ui| {
            for (index, appearance) in Appearance::ALL.into_iter().enumerate() {
                let cell = Rect::new(rect.x + (width + gap) * index as f32, rect.y, width, rect.h);
                let id = ui.id_index(index);
                let response = ui.interact(id, cell);
                if response.clicked && *selected != index {
                    *selected = index;
                    total.changed = true;
                }
                total.hovered |= response.hovered;
                total.clicked |= response.clicked;
                if !ui.is_painting() {
                    continue;
                }
                let chosen = *selected == index;
                let radius = ui.theme.small_radius;
                if chosen {
                    ui.canvas.fill_rounded_rect(cell, radius, ui.theme.accent);
                    ui.canvas.fill_rounded_rect(
                        cell.inset(3.0),
                        radius - 3.0,
                        ui.surface_color(response),
                    );
                } else {
                    ui.canvas
                        .fill_rounded_rect(cell, radius, ui.surface_color(response));
                }
                let mut inner = cell.inset(8.0);
                let name = inner.take_bottom(32.0);
                // A drop with a droplet fused to it, like the menu's.
                let center = inner.center();
                let size = (inner.h * 0.5).min(inner.w * 0.32);
                let main_center = Point::new(center.x - size * 0.18, center.y);
                let main_radius = size * 0.82;
                let sub_center = Point::new(center.x + size * 0.86, center.y + size * 0.42);
                let sub_radius = size * 0.34;
                // Subtle contact shadow so light drops (Cream & bubbles) stand
                // out cleanly on light appearance cards too.
                for (pad, alpha) in [(3.5_f32, 16_u8), (1.5_f32, 26_u8)] {
                    let shadow = Color::BLACK.with_alpha(alpha);
                    ui.canvas.fill_circle(
                        Point::new(main_center.x, main_center.y + 1.5),
                        main_radius + pad,
                        shadow,
                    );
                    ui.canvas.fill_circle(
                        Point::new(sub_center.x, sub_center.y + 1.5),
                        sub_radius + pad,
                        shadow,
                    );
                }
                let mut field = GooField::new(size * 0.45);
                field.push(GooShape::circle(main_center, main_radius));
                field.push(GooShape::circle(sub_center, sub_radius));
                ui.canvas.goo(&field, &appearance.liquid());
                let style = if chosen {
                    ui.theme.text_style(TextRole::BodyStrong)
                } else {
                    ui.theme.text_style(TextRole::Body)
                };
                ui.fonts
                    .draw_in(ui.canvas, style, name, Align::Center, appearance.name());
            }
        });
        total
    }

    /// Vertical tab list (sidebar). Returns `changed` when another tab is chosen.
    pub fn tabs(
        &mut self,
        key: &str,
        rect: Rect,
        labels: &[&str],
        selected: &mut usize,
    ) -> Response {
        let mut total = Response::default();
        let row_height = self.theme.row_height;
        self.scope(key, |ui| {
            for (index, label) in labels.iter().enumerate() {
                let row = Rect::new(
                    rect.x,
                    rect.y + row_height * index as f32,
                    rect.w,
                    row_height - 6.0,
                );
                if row.bottom() > rect.bottom() {
                    break;
                }
                let id = ui.id_index(index);
                let response = ui.interact(id, row);
                if response.clicked && *selected != index {
                    *selected = index;
                    total.changed = true;
                }
                total.hovered |= response.hovered;
                let is_selected = *selected == index;
                if is_selected {
                    ui.fill(row, ui.theme.small_radius, ui.theme.surface_active);
                    let bar = Rect::new(row.x, row.y + 12.0, 5.0, row.h - 24.0);
                    ui.fill(bar, 2.5, ui.theme.accent);
                } else if response.hovered {
                    ui.fill(row, ui.theme.small_radius, ui.theme.surface_hover);
                }
                let role = if is_selected {
                    TextRole::BodyStrong
                } else {
                    TextRole::Body
                };
                let style = ui.theme.text_style(role);
                ui.text(row.inset_xy(22.0, 0.0), style, Align::Start, label);
            }
        });
        total
    }

    /// Scrollable single-selection list; scroll with `PointerInput::scroll`.
    pub fn list(
        &mut self,
        key: &str,
        rect: Rect,
        items: &[ListItem<'_>],
        selected: &mut Option<usize>,
    ) -> Response {
        let id = self.id(key);
        let row_height = self.theme.row_height
            + if items.iter().any(|i| i.subtitle.is_some()) {
                12.0
            } else {
                0.0
            };
        let content = row_height * items.len() as f32;
        let max_scroll = (content - rect.h).max(0.0);
        let hovered = self.input.position.is_some_and(|p| rect.contains(p));
        let mut offset = self
            .state
            .scroll
            .get(&id)
            .copied()
            .unwrap_or(0.0)
            .clamp(0.0, max_scroll);
        let mut total = Response {
            hovered,
            ..Response::default()
        };
        if self.pass == Pass::Interact && hovered && self.input.scroll != 0.0 {
            let next = (offset + self.input.scroll * row_height).clamp(0.0, max_scroll);
            if next != offset {
                offset = next;
                self.changed = true;
            }
        }
        if self.pass == Pass::Interact {
            if offset == 0.0 {
                self.state.scroll.remove(&id);
            } else {
                self.state.scroll.insert(id, offset);
            }
        }
        self.fill(
            rect,
            self.theme.small_radius,
            self.theme.surface.with_alpha(160),
        );
        let previous_clip = self.canvas.set_clip(rect.intersect(self.canvas.clip()));
        self.scopes.push(id);
        let first = (offset / row_height).floor() as usize;
        for (index, &item) in items.iter().enumerate().skip(first) {
            let row = Rect::new(
                rect.x,
                rect.y + row_height * index as f32 - offset,
                rect.w,
                row_height,
            );
            if row.y >= rect.bottom() {
                break;
            }
            let row_id = self.id_index(index);
            let response = self.interact(row_id, row);
            if response.clicked && *selected != Some(index) {
                *selected = Some(index);
                total.changed = true;
            }
            total.clicked |= response.clicked;
            let inner = row.inset_xy(6.0, 3.0);
            if *selected == Some(index) {
                self.fill(
                    inner,
                    self.theme.small_radius - 2.0,
                    self.theme.surface_active,
                );
            } else if response.hovered {
                self.fill(
                    inner,
                    self.theme.small_radius - 2.0,
                    self.theme.surface_hover,
                );
            }
            let mut text_area = inner.inset_xy(16.0, 6.0);
            match item.subtitle {
                Some(subtitle) => {
                    let title_area = text_area.take_top(text_area.h * 0.55);
                    let body = self.theme.text_style(TextRole::Body);
                    self.text(title_area, body, Align::Start, item.title);
                    let dim = self.theme.text_style(TextRole::Dim);
                    self.text(text_area, dim, Align::Start, subtitle);
                }
                None => {
                    let body = self.theme.text_style(TextRole::Body);
                    self.text(text_area, body, Align::Start, item.title);
                }
            }
        }
        self.scopes.pop();
        self.canvas.set_clip(previous_clip);
        if max_scroll > 0.0 && self.is_painting() {
            let track = Rect::new(rect.right() - 8.0, rect.y + 6.0, 4.0, (rect.h - 12.0).max(0.0));
            let thumb_h = (track.h * rect.h / content).max(24.0).min(track.h);
            let thumb_y = track.y + (track.h - thumb_h) * (offset / max_scroll);
            let color = self.theme.text_dim.with_alpha(160);
            self.canvas.fill_rounded_rect(
                Rect::new(track.x, thumb_y, track.w, thumb_h),
                2.0,
                color,
            );
        }
        total
    }

    /// 4×3 keypad for IPs and pairing codes: digits, `.` and a drawn
    /// backspace key. Edits `text` up to `max_len` characters.
    pub fn keypad(&mut self, key: &str, rect: Rect, text: &mut String, max_len: usize) -> Response {
        const BACKSPACE: &str = "backspace";
        const KEYS: [&str; 12] = [
            "1", "2", "3", "4", "5", "6", "7", "8", "9", ".", "0", BACKSPACE,
        ];
        let mut total = Response::default();
        let gap = self.theme.gap;
        let rows = rect.rows::<4>(gap);
        self.scope(key, |ui| {
            for (row_index, row) in rows.iter().enumerate() {
                let cells = row.columns::<3>(gap);
                for (column, cell) in cells.iter().enumerate() {
                    let label = KEYS[row_index * 3 + column];
                    let response = if label == BACKSPACE {
                        ui.icon_button(label, *cell, Icon::Backspace)
                    } else {
                        ui.button(label, *cell, label)
                    };
                    if response.clicked {
                        if label == BACKSPACE {
                            total.changed |= text.pop().is_some();
                        } else if text.chars().count() < max_len {
                            text.push_str(label);
                            total.changed = true;
                        }
                    }
                    total.hovered |= response.hovered;
                }
            }
        });
        total
    }

    /// Progress ring (e.g. the hold-B indicator); `progress` in [0, 1].
    pub fn progress_ring(&mut self, center: Point, radius: f32, thickness: f32, progress: f32) {
        if self.is_painting() {
            let track = self.theme.border.with_alpha(180);
            self.canvas
                .stroke_arc(center, radius, thickness, 0.0, 1.0, track);
            self.canvas.stroke_arc(
                center,
                radius,
                thickness,
                0.0,
                progress.clamp(0.0, 1.0),
                self.theme.accent,
            );
        }
    }

    /// Transient message box with a colored edge.
    pub fn toast(&mut self, rect: Rect, kind: ToastKind, text: &str) {
        self.message_box(rect, kind);
        let style = self.theme.text_style(TextRole::Small);
        self.text(rect.inset_xy(24.0, 0.0), style, Align::Start, text);
    }

    /// Like [`Self::toast`], but the text wraps over as many lines as fit and
    /// the block is centred vertically.
    pub fn notice(&mut self, rect: Rect, kind: ToastKind, text: &str) {
        self.message_box(rect, kind);
        let inner = rect.inset_xy(24.0, 12.0);
        let style = self.theme.text_style(TextRole::Small);
        if !self.is_painting() {
            return;
        }
        let lines = self.fonts.wrap(style, text, inner.w);
        let metrics = self.fonts.line_metrics(style);
        let line_height = (metrics.ascent - metrics.descent + metrics.line_gap).ceil();
        let visible = ((inner.h / line_height).floor() as usize).clamp(1, lines.len().max(1));
        let block = visible as f32 * line_height;
        let top = inner.y + ((inner.h - block) * 0.5).max(0.0);
        let area = Rect::new(inner.x, top, inner.w, block);
        self.draw_lines(area, style, &lines, line_height);
    }

    /// Text wrapped at word boundaries inside `rect`, starting at its top.
    /// Lines that do not fit are dropped and the last visible one ends with
    /// `…`. Returns the height used.
    pub fn paragraph(&mut self, rect: Rect, role: TextRole, text: &str) -> f32 {
        let style = self.theme.text_style(role);
        let metrics = self.fonts.line_metrics(style);
        let line_height = (metrics.ascent - metrics.descent + metrics.line_gap).ceil();
        let line_count = if self.is_painting() {
            let lines = self.fonts.wrap(style, text, rect.w);
            let count = lines.len();
            self.draw_lines(rect, style, &lines, line_height);
            count
        } else {
            self.fonts.wrapped_line_count(style, text, rect.w)
        };
        let visible = ((rect.h / line_height).floor() as usize).min(line_count);
        visible as f32 * line_height
    }

    fn draw_lines(&mut self, rect: Rect, style: TextStyle, lines: &[String], line_height: f32) {
        let ascent = self.fonts.line_metrics(style).ascent;
        let visible = ((rect.h / line_height).floor() as usize).min(lines.len());
        for (index, line) in lines.iter().take(visible).enumerate() {
            let truncated = index + 1 == visible && visible < lines.len();
            let text = if truncated {
                let mut text = self.fonts.ellipsize(style, &format!("{line} …"), rect.w);
                if !text.ends_with('…') {
                    text.push('…');
                }
                text
            } else {
                self.fonts.ellipsize(style, line, rect.w)
            };
            let baseline = rect.y + ascent + index as f32 * line_height;
            self.fonts
                .draw(self.canvas, style, rect.x, baseline.round(), &text);
        }
    }

    fn message_box(&mut self, rect: Rect, kind: ToastKind) {
        let accent = match kind {
            ToastKind::Info => self.theme.accent,
            ToastKind::Warning => self.theme.warning,
            ToastKind::Error => self.theme.danger,
        };
        self.fill(rect, self.theme.small_radius, self.theme.surface_active);
        let edge = Rect::new(rect.x, rect.y, 6.0, rect.h);
        if self.is_painting() {
            let previous = self.canvas.set_clip(edge.intersect(self.canvas.clip()));
            self.canvas
                .fill_rounded_rect(rect, self.theme.small_radius, accent);
            self.canvas.set_clip(previous);
        }
    }
}

/// Owns the canvas, fonts, theme and interaction state of one panel.
pub struct Panel {
    canvas: Canvas,
    fonts: Fonts,
    theme: Theme,
    state: UiState,
    scopes: Vec<WidgetId>,
    language: Language,
    dirty: bool,
    /// Regions to repaint when nothing forces a full repaint
    /// ([`Panel::invalidate_region`]).
    damage: Vec<Rect>,
    repaints: u64,
    /// Seconds on the clock flows and fades run on.
    now: f64,
    reduce_motion: bool,
    fade: Option<Fade>,
    /// A flow or a fade still moves: call [`Self::frame`] again soon.
    animating: bool,
}

/// Outcome of [`Panel::frame`].
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct FrameOutcome {
    /// Pixels changed: upload the canvas to the layer swapchain.
    pub repainted: bool,
    /// The pointer is over an interactive widget (e.g. to show a hand cursor).
    pub pointer_over_widget: bool,
    /// Only the region given to [`Panel::invalidate_region`] was painted;
    /// the rest of the canvas kept its pixels.
    pub partial: bool,
}

impl Panel {
    /// Panel with `theme` and Noto Sans for all text.
    pub fn new(width: u32, height: u32, theme: Theme) -> Result<Self, FontError> {
        Self::with_fonts(width, height, theme, Fonts::embedded()?)
    }

    /// Panel with the theme and fonts of an appearance.
    pub fn with_appearance(
        width: u32,
        height: u32,
        appearance: Appearance,
    ) -> Result<Self, FontError> {
        let fonts = Fonts::with_set(appearance.font_category().set())?;
        Self::with_fonts(width, height, appearance.theme(), fonts)
    }

    pub fn with_fonts(
        width: u32,
        height: u32,
        theme: Theme,
        fonts: Fonts,
    ) -> Result<Self, FontError> {
        Ok(Self {
            canvas: Canvas::new(width, height),
            fonts,
            theme,
            state: UiState::default(),
            scopes: Vec::new(),
            language: Language::default(),
            dirty: true,
            damage: Vec::new(),
            repaints: 0,
            now: 0.0,
            reduce_motion: false,
            fade: None,
            animating: false,
        })
    }

    pub fn canvas(&self) -> &Canvas {
        &self.canvas
    }

    pub fn theme(&self) -> &Theme {
        &self.theme
    }

    pub fn language(&self) -> Language {
        self.language
    }

    pub fn set_language(&mut self, language: Language) {
        if language != self.language {
            self.language = language;
            self.cancel_fade();
            self.dirty = true;
        }
    }

    /// Switches theme and fonts; repaints next frame if anything changed.
    /// On a font error the panel keeps its current look.
    pub fn set_appearance(&mut self, appearance: Appearance) -> Result<(), FontError> {
        let theme = appearance.theme();
        let set = appearance.font_category().set();
        if set != self.fonts.set() {
            self.fonts = Fonts::with_set(set)?;
            self.cancel_fade();
            self.dirty = true;
        }
        if theme != self.theme {
            self.theme = theme;
            self.cancel_fade();
            self.dirty = true;
        }
        Ok(())
    }

    /// Drops any cross-fade in flight (used on page/drop switches or hide
    /// so stale pixels from another page are never blended in).
    pub fn cancel_fade(&mut self) {
        if let Some(fade) = self.fade.take() {
            if let Some(to) = fade.to {
                self.canvas.write_region(fade.rect, &to);
            }
            self.animating = self.state.flows.values().any(|flow| flow.moving);
        }
    }

    pub fn fonts(&self) -> &Fonts {
        &self.fonts
    }

    /// Forces a repaint next frame (app data shown on screen changed).
    pub fn invalidate(&mut self) {
        self.dirty = true;
    }

    /// Repaints only `rect` next frame, unless something else forces a full
    /// repaint (hover, a change, [`Self::invalidate`]). For live numbers
    /// that change while nothing else does, like Pulso's wave: the build
    /// runs as usual but paints clipped to the region, so it costs what the
    /// region covers. Calls before the next frame add up: separate regions
    /// are painted one by one (a figure here, a wave there), overlapping
    /// ones are merged.
    pub fn invalidate_region(&mut self, rect: Rect) {
        if rect.is_empty() {
            return;
        }
        // Whole pixels: a clip edge inside a pixel would blend it twice.
        let x = rect.x.floor();
        let y = rect.y.floor();
        let snapped = Rect::new(x, y, rect.right().ceil() - x, rect.bottom().ceil() - y);
        let mut region = snapped.intersect(self.canvas.bounds());
        if region.is_empty() {
            return;
        }
        // Merging can make a region reach others: repeat until none touch.
        while let Some(index) = self
            .damage
            .iter()
            .position(|other| !other.intersect(region).is_empty())
        {
            region = region.union(self.damage.swap_remove(index));
        }
        self.damage.push(region);
        if self.damage.len() > MAX_REGIONS {
            let all = self.damage.drain(..).fold(Rect::default(), Rect::union);
            self.damage.push(all);
        }
    }

    /// Sets the clock, in seconds, that flows and fades run on; call it
    /// before each [`Self::frame`].
    pub fn set_time(&mut self, seconds: f64) {
        self.now = seconds;
    }

    /// With reduced motion, flows jump to their target. Cross-fades stay:
    /// they do not move anything.
    pub fn set_reduce_motion(&mut self, on: bool) {
        self.reduce_motion = on;
    }

    /// A flow or a cross-fade is under way: the next [`Self::frame`] will
    /// repaint, so it should come at the display's pace.
    pub fn animating(&self) -> bool {
        self.animating
    }

    /// Number of paint passes so far (for tests and stats).
    pub fn repaints(&self) -> u64 {
        self.repaints
    }

    /// Runs one UI frame; see the module docs for the two-pass contract.
    pub fn frame(
        &mut self,
        input: PointerInput,
        mut build: impl FnMut(&mut Ui<'_>),
    ) -> FrameOutcome {
        let pressed_edge = input.primary && !self.state.previous_primary;
        let released_edge = !input.primary && self.state.previous_primary;
        let before = (self.state.hot, self.state.active);
        self.scopes.clear();
        let (next_hot, changed) = {
            let mut ui = Ui {
                pass: Pass::Interact,
                canvas: &mut self.canvas,
                fonts: &mut self.fonts,
                theme: &self.theme,
                language: self.language,
                state: &mut self.state,
                input,
                pressed_edge,
                released_edge,
                next_hot: None,
                scopes: &mut self.scopes,
                changed: false,
                now: self.now,
                reduce_motion: self.reduce_motion,
            };
            ui.canvas.reset_clip();
            build(&mut ui);
            (ui.next_hot, ui.changed)
        };
        let moving = std::mem::take(&mut self.state.moving);
        for region in &moving {
            self.invalidate_region(*region);
        }
        self.state
            .flows
            .retain(|_, flow| std::mem::take(&mut flow.seen));
        if let Some((rect, through)) = self.state.fade_request.take() {
            if !rect.is_empty() {
                // Whole pixels, so the snapshots line up.
                let x = rect.x.floor();
                let y = rect.y.floor();
                let rect = Rect::new(x, y, rect.right().ceil() - x, rect.bottom().ceil() - y)
                    .intersect(self.canvas.bounds());
                if !rect.is_empty() {
                    // From what is on screen, a fade under way included.
                    let from = self.canvas.read_region(rect);
                    self.fade = Some(Fade {
                        rect,
                        from,
                        through: through.premultiplied(),
                        to: None,
                        start: self.now,
                    });
                }
            }
        }
        self.state.hot = next_hot;
        if !input.primary {
            self.state.active = None;
        }
        self.state.previous_primary = input.primary;
        let after = (self.state.hot, self.state.active);
        let full = self.dirty || changed || before != after;
        let regions = std::mem::take(&mut self.damage);
        let partial = !full && !regions.is_empty();
        let repaint = full || partial;
        let fade_touched = self.fade.as_ref().is_some_and(|fade| {
            full || regions.iter().any(|r| !r.intersect(fade.rect).is_empty())
        });
        // Paint over the region as painted, not over the mix.
        if fade_touched {
            if let Some(Fade {
                rect, to: Some(to), ..
            }) = &self.fade
            {
                self.canvas.write_region(*rect, to);
            }
        }
        // A full repaint is one pass without a clip.
        let passes: Vec<Option<Rect>> = if full {
            vec![None]
        } else {
            regions.into_iter().map(Some).collect()
        };
        for region in passes {
            self.scopes.clear();
            let mut ui = Ui {
                pass: Pass::Paint,
                canvas: &mut self.canvas,
                fonts: &mut self.fonts,
                theme: &self.theme,
                language: self.language,
                state: &mut self.state,
                input,
                pressed_edge: false,
                released_edge: false,
                next_hot: None,
                scopes: &mut self.scopes,
                changed: false,
                now: self.now,
                reduce_motion: self.reduce_motion,
            };
            match region {
                Some(region) => {
                    ui.canvas.set_clip(region);
                }
                None => ui.canvas.reset_clip(),
            }
            build(&mut ui);
            ui.canvas.reset_clip();
        }
        if repaint {
            self.dirty = false;
            self.repaints += 1;
        }
        let fading = self.fade_step(fade_touched);
        self.animating = self.state.flows.values().any(|flow| flow.moving) || self.fade.is_some();
        FrameOutcome {
            repainted: repaint || fading,
            pointer_over_widget: next_hot.is_some(),
            partial: partial || (fading && !full),
        }
    }

    /// Mixes the fading region for this frame; true if it changed pixels.
    fn fade_step(&mut self, painted_fade: bool) -> bool {
        let Some(fade) = self.fade.as_mut() else {
            return false;
        };
        if painted_fade || fade.to.is_none() {
            fade.to = Some(self.canvas.read_region(fade.rect));
        }
        let t = ((self.now - fade.start) as f32 / FADE_SECONDS).clamp(0.0, 1.0);
        if !t.is_finite() || t >= 1.0 {
            // Put the clean destination pixels back when nothing repainted the
            // region this frame, then drop the fade.
            if !painted_fade {
                if let Some(to) = &fade.to {
                    self.canvas.write_region(fade.rect, to);
                }
            }
            self.fade = None;
            return true;
        }
        let eased = t * t * (3.0 - 2.0 * t);
        if eased < 0.5 {
            self.canvas
                .blend_region_color(fade.rect, &fade.from, fade.through, eased * 2.0, true);
        } else if let Some(to) = &fade.to {
            self.canvas
                .blend_region_color(fade.rect, to, fade.through, eased * 2.0 - 1.0, false);
        }
        true
    }
}

const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;

/// FNV-1a 64 continuing from `state`.
pub(crate) fn fnv1a(state: u64, bytes: &[u8]) -> u64 {
    bytes.iter().fold(state, |hash, byte| {
        (hash ^ u64::from(*byte)).wrapping_mul(FNV_PRIME)
    })
}

/// FNV-1a 64 of `bytes` (golden image hashes).
pub fn fnv1a64(bytes: &[u8]) -> u64 {
    fnv1a(FNV_OFFSET, bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn panel() -> Panel {
        Panel::new(400, 300, Theme::default()).unwrap()
    }

    fn at(x: f32, y: f32, primary: bool) -> PointerInput {
        PointerInput {
            position: Some(Point::new(x, y)),
            primary,
            scroll: 0.0,
        }
    }

    fn ink_rows(canvas: &Canvas) -> Vec<u32> {
        (0..canvas.bounds().h as u32)
            .filter(|y| (0..canvas.bounds().w as u32).any(|x| canvas.pixel(x, *y)[3] > 0))
            .collect()
    }

    const OPTIONS: [&str; 3] = ["Auto", "H.264", "HEVC"];
    const SELECT: Rect = Rect::new(20.0, 20.0, 360.0, 56.0);

    /// A plate under a liquid selection, as the lens draws it.
    fn select_screen(ui: &mut Ui<'_>, selected: &mut usize) {
        ui.background();
        ui.liquid_select("s", SELECT, &OPTIONS, selected);
    }

    /// The selection painted at rest on `selected`, for comparison.
    fn resting(selected: usize) -> u64 {
        let mut panel = panel();
        let mut selected = selected;
        panel.frame(PointerInput::default(), |ui| {
            select_screen(ui, &mut selected)
        });
        crate::canvas_hash(panel.canvas())
    }

    /// Clicks the third option at t = 0 and returns the panel.
    fn click_third(reduce_motion: bool, selected: &mut usize) -> Panel {
        let mut panel = panel();
        panel.set_reduce_motion(reduce_motion);
        let third = SELECT.x + SELECT.w * 5.0 / 6.0;
        panel.frame(PointerInput::default(), |ui| select_screen(ui, selected));
        for primary in [true, false] {
            panel.frame(at(third, SELECT.center().y, primary), |ui| {
                select_screen(ui, selected)
            });
        }
        assert_eq!(*selected, 2);
        panel
    }

    #[test]
    fn liquid_flows_to_the_new_choice_repainting_only_its_row_and_lands() {
        let mut selected = 0;
        let mut panel = click_third(false, &mut selected);
        assert!(panel.animating());
        // Leave the pointer outside: hover would force full repaints.
        let away = PointerInput::default();
        // Leaving the option is a full repaint; from here only the row.
        panel.frame(away, |ui| select_screen(ui, &mut selected));
        let mut hashes = Vec::new();
        let mut t = 0.0;
        while panel.animating() {
            t += 1.0 / 72.0;
            assert!(t < 0.5, "still flowing at {t} s");
            panel.set_time(t);
            let outcome = panel.frame(away, |ui| select_screen(ui, &mut selected));
            assert!(outcome.repainted && outcome.partial, "{t}");
            hashes.push(crate::canvas_hash(panel.canvas()));
        }
        // Most of the way in about 180 ms, within half a pixel by 0.3 s,
        // then one exact frame.
        assert!((0.15..=0.32).contains(&t), "{t}");
        let first = hashes.first().copied().unwrap();
        assert_ne!(first, resting(0));
        assert_ne!(first, resting(2));
        assert_eq!(hashes.last().copied(), Some(resting(2)));
        panel.set_time(t + 1.0);
        let outcome = panel.frame(away, |ui| select_screen(ui, &mut selected));
        assert!(!outcome.repainted && !panel.animating());
    }

    #[test]
    fn with_reduced_motion_the_liquid_jumps_to_the_choice() {
        let mut selected = 0;
        let panel = click_third(true, &mut selected);
        assert!(!panel.animating());
        assert_eq!(crate::canvas_hash(panel.canvas()), resting(2));
    }

    #[test]
    fn cross_fade_mixes_the_old_page_into_the_new_one_then_lands() {
        let mut panel = panel();
        let page = Rect::new(100.0, 100.0, 200.0, 100.0);
        let old = Color::rgb(200, 40, 40);
        let new = Color::rgb(40, 40, 200);
        let plate = Color::rgb(30, 30, 30);
        let paint = |panel: &mut Panel, color: Color, fade: bool, t: f64| {
            panel.set_time(t);
            panel.invalidate();
            panel.frame(PointerInput::default(), |ui| {
                if fade {
                    ui.cross_fade(page, plate);
                }
                ui.background();
                ui.plate(page, color);
            });
            panel.canvas().pixel(200, 150)
        };
        let before = paint(&mut panel, old, false, 0.0);
        // The frame that switches still shows the old page.
        assert_eq!(paint(&mut panel, new, true, 1.0), before);
        assert!(panel.animating());
        let at = |part: f32| 1.0 + f64::from(FADE_SECONDS * part);
        // The old page leaves, the plate shows alone, the new page comes.
        let leaving = paint(&mut panel, new, false, at(0.3));
        assert!(leaving[0] < before[0] && leaving[0] > 30, "{leaving:?}");
        assert!(leaving[2] <= before[2], "{leaving:?}");
        let halfway = paint(&mut panel, new, false, at(0.5));
        assert_eq!(halfway, plate.premultiplied());
        let coming = paint(&mut panel, new, false, at(0.7));
        assert!(coming[2] > 40 && coming[0] <= 40, "{coming:?}");
        // Outside the page nothing mixes.
        assert_eq!(panel.canvas().pixel(20, 20), panel.canvas().pixel(390, 290));
        let after = paint(&mut panel, new, false, 1.0 + f64::from(FADE_SECONDS));
        assert!(!panel.animating());
        let mut fresh = Panel::new(400, 300, Theme::default()).unwrap();
        assert_eq!(after, paint(&mut fresh, new, false, 0.0));
    }

    #[test]
    fn paragraph_wraps_inside_its_rect_and_truncates_with_ellipsis() {
        let mut panel = panel();
        let text = "Lost the connection to the PC. Check that snail-server is still running and that the Wi-Fi is stable.";
        let rect = Rect::new(20.0, 40.0, 240.0, 70.0);
        let mut used = 0.0;
        panel.frame(PointerInput::default(), |ui| {
            used = ui.paragraph(rect, TextRole::Small, text);
        });
        // Two 20 px lines fit in 70 px; the rest is cut.
        assert!(used > 40.0 && used <= 70.0, "{used}");
        let rows = ink_rows(panel.canvas());
        assert!(rows.first().is_some_and(|y| *y as f32 >= rect.y));
        assert!(rows.last().is_some_and(|y| (*y as f32) < rect.bottom()));
        let columns = (0..400)
            .filter(|x| (0..300).any(|y| panel.canvas().pixel(*x, y)[3] > 0))
            .collect::<Vec<_>>();
        assert!(columns.first().is_some_and(|x| *x >= 20));
        assert!(columns.last().is_some_and(|x| *x < 260));
    }

    #[test]
    fn module_note_sits_right_on_the_title_line_after_its_dot() {
        let rect = Rect::new(20.0, 20.0, 360.0, 200.0);
        let ink = |dot: Option<Color>| {
            let mut panel = panel();
            panel.frame(PointerInput::default(), |ui| {
                ui.module_note(rect, "On reopen", Color::WHITE, dot);
            });
            let canvas = panel.canvas();
            let inked = |x: u32, y: u32| canvas.pixel(x, y)[3] > 0;
            let columns: Vec<u32> = (0..400)
                .filter(|x| (0..300).any(|y| inked(*x, y)))
                .collect();
            let rows: Vec<u32> = (0..300)
                .filter(|y| (0..400).any(|x| inked(x, *y)))
                .collect();
            (columns, rows)
        };
        let (columns, rows) = ink(None);
        let head = rect.y + RULE..rect.y + RULE + MODULE_HEAD;
        assert!(rows.iter().all(|y| head.contains(&(*y as f32))), "{rows:?}");
        // Right-aligned, well clear of the eyebrow on the left.
        assert!(columns.last().is_some_and(|x| *x as f32 <= rect.right()));
        assert!(columns.first().is_some_and(|x| *x as f32 > rect.center().x));
        let (dotted, _) = ink(Some(Color::WHITE));
        let first = |c: &[u32]| c.first().copied().unwrap_or(0);
        let gap = first(&columns) as f32 - first(&dotted) as f32;
        assert!((15.0..=30.0).contains(&gap), "dot before the text: {gap}");
    }

    #[test]
    fn notice_shows_several_lines_when_text_is_long() {
        let mut short = panel();
        let mut long = panel();
        let rect = Rect::new(10.0, 10.0, 380.0, 120.0);
        short.frame(PointerInput::default(), |ui| {
            ui.notice(rect, ToastKind::Warning, "Short");
        });
        long.frame(PointerInput::default(), |ui| {
            ui.notice(
                rect,
                ToastKind::Error,
                "This PC uses an incompatible SnailXR version. Update the PC or the headset app.",
            );
        });
        let text_rows = |panel: &Panel| {
            // Text is light; the box is dark. Count rows with bright pixels.
            (0..300)
                .filter(|y| (40..380).any(|x| panel.canvas().pixel(x, *y)[0] > 160))
                .count()
        };
        assert!(text_rows(&long) > text_rows(&short) * 2);
    }

    #[test]
    fn idle_frames_do_not_repaint() {
        let mut panel = panel();
        let mut build = |ui: &mut Ui<'_>| {
            ui.background();
            ui.button("ok", Rect::new(10.0, 10.0, 100.0, 50.0), "OK");
        };
        assert!(panel.frame(PointerInput::default(), &mut build).repainted);
        for _ in 0..10 {
            assert!(!panel.frame(PointerInput::default(), &mut build).repainted);
        }
        // Moving inside the same widget, or outside all widgets, is free.
        assert!(
            panel.frame(at(20.0, 20.0, false), &mut build).repainted,
            "hover in"
        );
        assert!(!panel.frame(at(60.0, 30.0, false), &mut build).repainted);
        assert!(
            panel.frame(at(300.0, 200.0, false), &mut build).repainted,
            "hover out"
        );
        assert!(!panel.frame(at(310.0, 210.0, false), &mut build).repainted);
        panel.invalidate();
        assert!(panel.frame(at(310.0, 210.0, false), &mut build).repainted);
        assert_eq!(panel.repaints(), 4);
    }

    #[test]
    fn click_requires_press_and_release_on_the_same_widget() {
        let mut panel = panel();
        let mut clicks = 0;
        let mut frame = |panel: &mut Panel, input| {
            panel.frame(input, |ui| {
                if ui
                    .button("a", Rect::new(0.0, 0.0, 100.0, 50.0), "A")
                    .clicked
                {
                    clicks += 1;
                }
                ui.button("b", Rect::new(0.0, 100.0, 100.0, 50.0), "B");
            });
        };
        frame(&mut panel, at(10.0, 10.0, false));
        frame(&mut panel, at(10.0, 10.0, true));
        frame(&mut panel, at(10.0, 10.0, true));
        frame(&mut panel, at(10.0, 10.0, false));
        // Press on A, release on B: no click.
        frame(&mut panel, at(10.0, 10.0, true));
        frame(&mut panel, at(10.0, 110.0, false));
        // Press outside, release on A: no click.
        frame(&mut panel, at(300.0, 10.0, true));
        frame(&mut panel, at(10.0, 10.0, false));
        assert_eq!(clicks, 1, "clicks are reported once, in the interact pass");
    }

    #[test]
    fn toggle_slider_segmented_and_keypad_edit_values() {
        let mut panel = panel();
        let mut on = false;
        let mut value = 50.0_f32;
        let mut choice = 0_usize;
        let mut ip = String::new();
        let mut frame = |panel: &mut Panel, input| {
            panel.frame(input, |ui| {
                ui.toggle("t", Rect::new(0.0, 0.0, 400.0, 50.0), "Toggle", &mut on);
                ui.slider(
                    "s",
                    Rect::new(0.0, 60.0, 400.0, 60.0),
                    "Slider",
                    "",
                    &mut value,
                    0.0,
                    100.0,
                    10.0,
                );
                ui.segmented(
                    "g",
                    Rect::new(0.0, 130.0, 300.0, 40.0),
                    &["A", "B", "C"],
                    &mut choice,
                );
                ui.keypad("k", Rect::new(0.0, 180.0, 300.0, 120.0), &mut ip, 3);
            });
        };
        frame(&mut panel, at(10.0, 10.0, true));
        frame(&mut panel, at(10.0, 10.0, false));
        // Drag the slider to the far right (track spans x 16..384).
        frame(&mut panel, at(200.0, 105.0, true));
        frame(&mut panel, at(390.0, 105.0, true));
        frame(&mut panel, at(390.0, 105.0, false));
        frame(&mut panel, at(250.0, 150.0, true));
        frame(&mut panel, at(250.0, 150.0, false));
        // Keypad cell "1" is the first cell; type four times with max_len 3.
        for _ in 0..4 {
            frame(&mut panel, at(20.0, 190.0, true));
            frame(&mut panel, at(20.0, 190.0, false));
        }
        assert!(on);
        assert_eq!(value, 100.0);
        assert_eq!(choice, 2);
        assert_eq!(ip, "111");
    }

    #[test]
    fn list_scrolls_selects_and_clips() {
        let mut panel = panel();
        let names: Vec<String> = (0..20).map(|i| format!("PC {i}")).collect();
        let items: Vec<ListItem<'_>> = names
            .iter()
            .map(|title| ListItem {
                title,
                subtitle: None,
            })
            .collect();
        let mut selected = None;
        let rect = Rect::new(0.0, 0.0, 300.0, 200.0);
        let mut frame = |panel: &mut Panel, input| {
            panel.frame(input, |ui| {
                ui.list("l", rect, &items, &mut selected);
            })
        };
        let scrolled = frame(
            &mut panel,
            PointerInput {
                scroll: 2.0,
                ..at(10.0, 10.0, false)
            },
        );
        assert!(scrolled.repainted);
        frame(&mut panel, at(10.0, 10.0, true));
        frame(&mut panel, at(10.0, 10.0, false));
        // Clicking below the list (clipped rows) selects nothing new.
        frame(&mut panel, at(10.0, 250.0, true));
        frame(&mut panel, at(10.0, 250.0, false));
        assert_eq!(selected, Some(2), "two rows scrolled away");
    }

    #[test]
    fn language_switch_repaints() {
        let mut panel = panel();
        let mut seen = Vec::new();
        let mut build = |ui: &mut Ui<'_>| {
            if ui.is_painting() {
                seen.push(ui.tr(TextId::TabGeneral));
            }
        };
        panel.frame(PointerInput::default(), &mut build);
        panel.set_language(Language::Spanish);
        panel.frame(PointerInput::default(), &mut build);
        panel.set_language(Language::Spanish);
        panel.frame(PointerInput::default(), &mut build);
        assert_eq!(seen, ["General", "General"]);
        let mut seen = Vec::new();
        panel.set_language(Language::English);
        panel.frame(PointerInput::default(), |ui| {
            seen.push(ui.tr(TextId::TabDesktop))
        });
        assert_eq!(seen, ["Desktop", "Desktop"]);
    }

    #[test]
    fn set_appearance_switches_theme_fonts_and_repaints() {
        let mut panel = panel();
        let build = |ui: &mut Ui<'_>| {
            ui.background();
            ui.label(
                Rect::new(10.0, 10.0, 300.0, 40.0),
                TextRole::Title,
                Align::Start,
                "SnailXR",
            );
        };
        assert!(panel.frame(PointerInput::default(), build).repainted);
        assert!(!panel.frame(PointerInput::default(), build).repainted);
        let before = panel.canvas().pixels().to_vec();
        panel.set_appearance(Appearance::PinkBubblegum).unwrap();
        assert_eq!(*panel.theme(), Appearance::PinkBubblegum.theme());
        assert_eq!(
            panel.fonts().set(),
            Appearance::PinkBubblegum.font_category().set()
        );
        assert!(panel.frame(PointerInput::default(), build).repainted);
        assert_ne!(panel.canvas().pixels(), &before[..]);
    }

    /// A screen whose figure (in `FIGURE`) and corner text change; the
    /// button gives it hover and a translucent plate makes double painting
    /// visible.
    fn live_screen(figure: &str, corner: &str) -> impl FnMut(&mut Ui<'_>) {
        let (figure, corner) = (figure.to_owned(), corner.to_owned());
        move |ui: &mut Ui<'_>| {
            ui.background();
            let plate = ui.theme().surface.with_alpha(120);
            ui.plate(Rect::new(10.0, 10.0, 380.0, 280.0), plate);
            ui.label(FIGURE, TextRole::Hero, Align::Center, &figure);
            ui.label(
                Rect::new(20.0, 240.0, 160.0, 40.0),
                TextRole::Body,
                Align::Start,
                &corner,
            );
            ui.button("b", Rect::new(220.0, 230.0, 160.0, 56.0), "OK");
        }
    }

    const FIGURE: Rect = Rect::new(100.0, 60.0, 200.0, 100.0);

    #[test]
    fn region_repaint_matches_a_full_repaint() {
        let mut panel = panel();
        panel.frame(PointerInput::default(), live_screen("38", "a"));
        panel.invalidate_region(FIGURE);
        let outcome = panel.frame(PointerInput::default(), live_screen("142", "a"));
        assert!(outcome.repainted && outcome.partial);
        let mut fresh = Panel::new(400, 300, Theme::default()).unwrap();
        fresh.frame(PointerInput::default(), live_screen("142", "a"));
        assert_eq!(panel.canvas().pixels(), fresh.canvas().pixels());
    }

    #[test]
    fn region_repaint_leaves_the_rest_alone() {
        let mut panel = panel();
        panel.frame(PointerInput::default(), live_screen("38", "a"));
        let before = panel.canvas().pixels().to_vec();
        // The corner text changes too, but only the figure is invalidated.
        panel.invalidate_region(FIGURE.inset(0.4));
        panel.frame(PointerInput::default(), live_screen("142", "zzz"));
        let width = panel.canvas().width();
        for (index, (now, was)) in panel.canvas().pixels().iter().zip(&before).enumerate() {
            let (x, y) = (index as u32 % width, index as u32 / width);
            let inside = FIGURE.contains(Point::new(x as f32 + 0.5, y as f32 + 0.5));
            if !inside {
                assert_eq!(now, was, "({x}, {y}) is outside the region");
            }
        }
        assert_ne!(panel.canvas().pixels(), &before[..]);
    }

    #[test]
    fn hover_or_invalidate_turns_a_region_into_a_full_repaint() {
        let mut panel = panel();
        panel.frame(PointerInput::default(), live_screen("38", "a"));
        panel.invalidate_region(FIGURE);
        let hover = at(300.0, 258.0, false);
        let outcome = panel.frame(hover, live_screen("38", "a"));
        assert!(outcome.repainted && !outcome.partial);
        panel.invalidate_region(FIGURE);
        panel.invalidate();
        assert!(!panel.frame(hover, live_screen("38", "a")).partial);
        // A region is used once.
        assert!(!panel.frame(hover, live_screen("38", "a")).repainted);
    }

    #[test]
    fn regions_add_up_and_stay_on_the_canvas() {
        let mut panel = panel();
        panel.invalidate_region(Rect::new(10.2, 10.0, 20.0, 20.0));
        panel.invalidate_region(Rect::new(-50.0, 100.0, 70.0, 10.5));
        let apart = vec![
            Rect::new(10.0, 10.0, 21.0, 20.0),
            Rect::new(0.0, 100.0, 20.0, 11.0),
        ];
        assert_eq!(panel.damage, apart);
        // Off the canvas: ignored.
        panel.invalidate_region(Rect::new(500.0, 0.0, 10.0, 10.0));
        assert_eq!(panel.damage, apart);
        // Touching both: one region.
        panel.invalidate_region(Rect::new(5.0, 25.0, 10.0, 80.0));
        assert_eq!(panel.damage, vec![Rect::new(0.0, 10.0, 31.0, 101.0)]);
    }

    #[test]
    fn clear_stays_inside_the_clip() {
        let mut canvas = Canvas::new(8, 8);
        canvas.clear(Color::WHITE);
        canvas.set_clip(Rect::new(2.0, 2.0, 3.0, 3.0));
        canvas.clear(Color::TRANSPARENT);
        assert_eq!(canvas.pixel(1, 1), [255; 4]);
        assert_eq!(canvas.pixel(2, 2), [0; 4]);
        assert_eq!(canvas.pixel(4, 4), [0; 4]);
        assert_eq!(canvas.pixel(5, 5), [255; 4]);
    }

    #[test]
    fn empty_and_nan_regions_do_not_mark_damage_or_clear_pixels() {
        let mut panel = panel();
        panel.frame(PointerInput::default(), |ui| {
            ui.plate(ui.bounds(), Color::WHITE);
        });
        // Fractional empty rect and NaN rect must be ignored.
        panel.invalidate_region(Rect::new(10.5, 10.5, 0.0, 0.0));
        panel.invalidate_region(Rect::new(f32::NAN, 0.0, 10.0, 10.0));
        assert!(panel.damage.is_empty());

        let mut canvas = Canvas::new(8, 8);
        canvas.clear(Color::WHITE);
        canvas.set_clip(Rect::new(3.5, 3.5, 0.0, 0.0));
        canvas.clear(Color::TRANSPARENT);
        assert_eq!(canvas.pixel(3, 3), [255; 4]);
    }

    #[test]
    fn cross_fade_can_be_cancelled_and_handles_empty_rect() {
        let mut panel = panel();
        let area = Rect::new(20.0, 20.0, 200.0, 100.0);
        panel.set_time(0.0);
        panel.frame(PointerInput::default(), |ui| {
            ui.plate(ui.bounds(), Color::BLACK);
            ui.fill(area, 0.0, Color::WHITE);
        });
        // Empty cross-fade must not start an animation.
        panel.set_time(0.1);
        let outcome = panel.frame(PointerInput::default(), |ui| {
            ui.cross_fade(Rect::new(10.5, 10.5, 0.0, 0.0), Color::BLACK);
            ui.plate(ui.bounds(), Color::BLACK);
        });
        assert!(!panel.animating());
        assert!(!outcome.repainted);

        // Real cross-fade starts even without a widget click and cancel_fade
        // restores the clean destination pixels immediately.
        panel.set_time(0.2);
        let mut trigger = true;
        panel.frame(PointerInput::default(), |ui| {
            if trigger {
                ui.cross_fade(area, Color::BLACK);
                trigger = false;
            }
            ui.plate(ui.bounds(), Color::BLACK);
            ui.fill(area, 0.0, Color::rgba(40, 200, 120, 255));
        });
        assert!(panel.animating());
        panel.cancel_fade();
        assert!(!panel.animating());
        assert_eq!(panel.canvas().pixel(50, 50), [40, 200, 120, 255]);
    }
}
