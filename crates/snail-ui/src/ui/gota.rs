//! «Gota» controls of the lens (HUD-3): liquid selection, droplet toggle,
//! liquid slider and level drop. They speak the language of the menu's
//! drops: what is chosen is liquid, what is on is a filled channel.
//!
//! The chosen option is marked by shape and weight (liquid and Bold); the
//! accent only marks what is live (a toggle that is on), as §3.3 of the
//! plan asks.
//! The liquid flows to a new choice and the toggle's drop slides, in about
//! 180 ms (HUD-9, [`Ui::flow`]).

use super::{Pass, Response, Ui};
use crate::appearance::Appearance;
use crate::canvas::goo::{GooField, GooShape};
use crate::color::Color;
use crate::fonts::{Align, TextStyle};
use crate::geom::{Point, Rect};
use crate::paint::Gradient;
use crate::theme::TextRole;

/// Size of the droplet toggle's channel.
pub const DROP_TOGGLE: (f32, f32) = (84.0, 46.0);
/// Width of the value right of a [`Ui::liquid_slider`].
pub const SLIDER_READOUT: f32 = 120.0;
/// Inset of the liquid inside its pool.
const POOL_INSET: f32 = 4.0;
/// Rim around lens liquid.
const RIM: f32 = 2.0;
/// Height of the liquid slider's channel and diameter of its drop.
const SLIDER_CHANNEL: f32 = 22.0;
const SLIDER_DROP: f32 = 44.0;
/// Height of the band the level drop's figure is centered in.
const READOUT_BAND: f32 = 80.0;
/// What a [`Ui::liquid_pill`] says.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Pill<'a> {
    pub title: &'a str,
    pub subtitle: Option<&'a str>,
    /// Short state on the right («Connected», «Available»).
    pub status: &'a str,
    /// Dot before the status, in its tone (accent, warning).
    pub tone: Option<Color>,
}

/// Highlight of the knob drops, brightest at the light's side.
const KNOB: Color = Color::hex(0xF4F6FA);
/// Name line under each drop of [`Ui::appearance_drops`].
const APPEARANCE_NAME: f32 = 32.0;
/// Size of the drops that are not chosen, and of a hovered one, relative
/// to the chosen drop.
const APPEARANCE_REST: f32 = 0.68;
const APPEARANCE_HOVER: f32 = 0.78;

impl Ui<'_> {
    /// Options in a pool; the chosen one is a pill of liquid with its label
    /// in Bold. For choices without an order (codec, optics, language).
    pub fn liquid_select(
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
        self.pool(rect);
        let inner = rect.inset(POOL_INSET);
        let width = inner.w / options.len() as f32;
        self.scope(key, |ui| {
            let cell =
                |index: usize| Rect::new(inner.x + width * index as f32, inner.y, width, inner.h);
            let mut hovered_index = None;
            for index in 0..options.len() {
                let id = ui.id_index(index);
                let response = ui.interact(id, cell(index));
                if response.clicked && *selected != index {
                    *selected = index;
                    total.changed = true;
                }
                if response.hovered {
                    hovered_index = Some(index);
                }
                total.hovered |= response.hovered;
                total.clicked |= response.clicked;
            }
            // The liquid flows from the old choice and stretches with its
            // speed; the label under it turns Bold when it gets there.
            let under = if *selected < options.len() {
                let id = ui.id("flow");
                let (x, speed) = ui.flow(id, cell(*selected).x, rect);
                if ui.is_painting() {
                    let stretch = (speed.abs() / 4000.0).min(0.3) * width;
                    let pill = Rect::new(x - stretch * 0.5, inner.y, width + stretch, inner.h);
                    ui.liquid(pill.intersect(inner), inner.h * 0.5);
                }
                Some(((x - inner.x) / width.max(1.0)).round().max(0.0) as usize)
            } else {
                None
            };
            if ui.is_painting() {
                for (index, option) in options.iter().enumerate() {
                    let cell = cell(index);
                    let style = if under == Some(index) {
                        TextStyle {
                            color: ui.theme.liquid_ink,
                            ..ui.theme.text_style(TextRole::BodyStrong)
                        }
                    } else {
                        let color = if hovered_index == Some(index) {
                            ui.theme.text
                        } else {
                            ui.theme.text_dim
                        };
                        TextStyle {
                            color,
                            ..ui.theme.text_style(TextRole::Body)
                        }
                    };
                    ui.text(cell.inset_xy(12.0, 0.0), style, Align::Center, option);
                }
            }
        });
        total
    }

    /// On/off as a drop in a channel: off, the drop rests on the left of an
    /// empty channel; on, it sits on the right and the channel fills with
    /// the accent. The channel is drawn at the left of `rect`, vertically
    /// centered, with `label` after it; the whole `rect` is the target.
    pub fn drop_toggle(
        &mut self,
        key: &str,
        rect: Rect,
        label: Option<&str>,
        value: &mut bool,
    ) -> Response {
        let id = self.id(key);
        let mut response = self.interact(id, rect);
        if response.clicked {
            *value = !*value;
            response.changed = true;
        }
        let (width, height) = DROP_TOGGLE;
        let channel = Rect::new(rect.x, rect.center().y - height * 0.5, width, height);
        if self.is_painting() {
            let radius = height * 0.5;
            if *value {
                let accent = self.theme.accent;
                let paint = Gradient::linear(
                    Point::new(channel.x, channel.y),
                    Point::new(channel.x, channel.bottom()),
                    &[lighten(accent, 0.25), accent],
                );
                self.canvas.fill_rounded_rect_paint(channel, radius, paint);
                self.canvas
                    .stroke_rounded_rect(channel, radius, RIM, darken(accent, 0.2));
            } else {
                self.pool(channel);
                if response.hovered {
                    let color = self.theme.text.with_alpha(20);
                    self.canvas.fill_rounded_rect(channel, radius, color);
                }
            }
        }
        let drop = height * 0.5 - 5.0;
        let target = if *value {
            channel.right() - 5.0 - drop
        } else {
            channel.x + 5.0 + drop
        };
        // The drop slides over; the shadow hangs 2.5 px below the channel.
        let (x, _) = self.flow(id, target, channel.inset(-4.0));
        if self.is_painting() {
            self.knob(Point::new(x, channel.center().y), drop);
        }
        if let Some(label) = label {
            let text = Rect::new(
                channel.right() + 14.0,
                rect.y,
                (rect.right() - channel.right() - 14.0).max(0.0),
                rect.h,
            );
            self.label(text, TextRole::Body, Align::Start, label);
        }
        response
    }

    /// A channel that fills with liquid up to the value, with a drop to
    /// drag and the value on the right ([`SLIDER_READOUT`] wide). For
    /// amounts outside the Imagen screens (menu hold time).
    #[allow(clippy::too_many_arguments)]
    pub fn liquid_slider(
        &mut self,
        key: &str,
        rect: Rect,
        readout: &str,
        value: &mut f32,
        min: f32,
        max: f32,
        step: f32,
    ) -> Response {
        let id = self.id(key);
        let mut area = rect;
        let value_rect = area.take_right(SLIDER_READOUT.min(rect.w * 0.4));
        area.take_right(self.theme.gap);
        // The drop stays inside the row at both ends.
        let track = area.inset_xy(SLIDER_DROP * 0.5, 0.0);
        let mut response = self.interact(id, area);
        if let Some(point) = self.drag_point(id) {
            let t = (point.x - track.x) / track.w.max(1.0);
            response.changed = set_from_fraction(value, t, min, max, step);
            self.changed |= response.changed;
        }
        let t = fraction(*value, min, max);
        if self.is_painting() {
            let channel = Rect::new(
                track.x - SLIDER_CHANNEL * 0.5,
                track.center().y - SLIDER_CHANNEL * 0.5,
                track.w + SLIDER_CHANNEL,
                SLIDER_CHANNEL,
            );
            self.pool(channel);
            let filled = Rect::new(
                channel.x,
                channel.y,
                SLIDER_CHANNEL + track.w * t,
                channel.h,
            );
            self.liquid(filled, SLIDER_CHANNEL * 0.5);
            let grow = if response.pressed || response.hovered {
                2.0
            } else {
                0.0
            };
            let center = Point::new(track.x + track.w * t, track.center().y);
            self.knob(center, SLIDER_DROP * 0.5 + grow);
        }
        let style = self.theme.text_style(TextRole::Value);
        self.text(value_rect, style, Align::End, readout);
        response
    }

    /// The level of a round drop: drag up or down to fill it. A 2-px line
    /// marks `reference` (100 %) and the figure sits in the middle. When
    /// `enabled` is false the drop is empty, its figure dim, and it does not
    /// react. The surface is flat: the level shows the chosen value, not a
    /// live signal (plan, decision 4). For volume and microphone gain.
    #[allow(clippy::too_many_arguments)]
    pub fn level_drop(
        &mut self,
        key: &str,
        rect: Rect,
        readout: &str,
        value: &mut f32,
        max: f32,
        reference: f32,
        step: f32,
        enabled: bool,
    ) -> Response {
        let id = self.id(key);
        let diameter = rect.w.min(rect.h);
        let drop = Rect::new(
            rect.center().x - diameter * 0.5,
            rect.center().y - diameter * 0.5,
            diameter,
            diameter,
        );
        let mut response = if enabled {
            self.interact(id, drop)
        } else {
            Response::default()
        };
        if enabled {
            if let Some(point) = self.drag_point(id) {
                let t = (drop.bottom() - point.y) / drop.h.max(1.0);
                response.changed = set_from_fraction(value, t, 0.0, max, step);
                self.changed |= response.changed;
            }
        }
        let center = drop.center();
        let radius = diameter * 0.5;
        if self.is_painting() {
            self.canvas
                .fill_circle(center, radius, self.theme.text.with_alpha(18));
            let level = if enabled {
                fraction(*value, 0.0, max)
            } else {
                0.0
            };
            if level > 0.0 {
                let surface = drop.bottom() - drop.h * level;
                let liquid = Rect::new(drop.x, surface, drop.w, drop.bottom() - surface);
                let previous = self.canvas.set_clip(liquid.intersect(self.canvas.clip()));
                let paint = self.liquid_paint(drop);
                self.canvas.fill_circle_paint(center, radius, paint);
                // Meniscus: the surface catches the light.
                let half = chord(radius, surface - center.y);
                let shine = Rect::new(center.x - half, surface, half * 2.0, 3.0);
                self.canvas.fill_rect(shine, Color::WHITE.with_alpha(90));
                self.canvas.set_clip(previous);
            }
            let reference = fraction(reference, 0.0, max);
            if reference > 0.0 && reference < 1.0 {
                let y = (drop.bottom() - drop.h * reference).round();
                let half = chord(radius, y - center.y) * 0.64;
                // The line stops short of the figure when they meet.
                let gap = if (y - center.y).abs() < READOUT_BAND * 0.5 {
                    let style = self.theme.text_style(TextRole::Hero).tabular();
                    self.fonts.measure(style, readout) * 0.5 + 12.0
                } else {
                    0.0
                };
                let color = self.theme.text.with_alpha(80);
                for (from, to) in [(-half, -gap), (gap, half)] {
                    // Stubs shorter than a figure's stroke read as dashes.
                    if to - from >= 40.0 {
                        let line = Rect::new(center.x + from, y - 1.0, to - from, super::RULE);
                        self.canvas.fill_rect(line, color);
                    }
                }
            }
            let rim = self.theme.liquid_rim.with_alpha(110);
            let ring = Rect::new(drop.x, drop.y, drop.w, drop.h);
            self.canvas.stroke_rounded_rect(ring, radius, RIM, rim);
        }
        let color = if enabled {
            self.theme.text
        } else {
            self.theme.text_dim
        };
        let style = TextStyle {
            color,
            ..self.theme.text_style(TextRole::Hero).tabular()
        };
        let band = Rect::new(drop.x, center.y - READOUT_BAND * 0.5, drop.w, READOUT_BAND);
        self.text(band, style, Align::Center, readout);
        response
    }

    /// A choice in a list, as a pill: title and subtitle on the left, a
    /// status with its dot on the right. The `chosen` one is liquid (the PC
    /// you are connected to), the others sit in a faint pool. A pill that
    /// is not `enabled` (a PC too old to talk to) is dim and ignores clicks.
    pub fn liquid_pill(
        &mut self,
        key: &str,
        rect: Rect,
        pill: Pill<'_>,
        chosen: bool,
        enabled: bool,
    ) -> Response {
        let id = self.id(key);
        let response = if enabled {
            self.interact(id, rect)
        } else {
            Response::default()
        };
        if !self.is_painting() {
            return response;
        }
        let radius = rect.h * 0.5;
        if chosen {
            self.liquid(rect, radius);
        } else {
            let alpha = if response.hovered && enabled { 30 } else { 16 };
            let fill = self.theme.text.with_alpha(alpha);
            self.canvas.fill_rounded_rect(rect, radius, fill);
        }
        let ink = self.theme.liquid_ink;
        let (title_color, dim) = match (chosen, enabled) {
            (true, _) => (ink, ink),
            (false, true) => (self.theme.text, self.theme.text_dim),
            (false, false) => (self.theme.text_dim, self.theme.text_dim),
        };
        // Text on liquid is Bold (§3.3 rule 8).
        let small = TextStyle {
            color: dim,
            weight: if chosen {
                crate::fonts::Weight::Bold
            } else {
                crate::fonts::Weight::Medium
            },
            ..self.theme.text_style(TextRole::Small)
        };
        let mut inner = rect.inset_xy(radius.min(30.0), 0.0);
        let status_w = self.fonts.measure(small, pill.status).min(inner.w * 0.4);
        let status = inner.take_right(status_w);
        self.text(status, small, Align::End, pill.status);
        if let Some(tone) = pill.tone {
            let center = Point::new(status.x - 16.0, status.center().y);
            if self.is_painting() {
                self.canvas.fill_circle(center, 5.0, tone);
            }
            inner.take_right(32.0);
        } else {
            inner.take_right(16.0);
        }
        let title = TextStyle {
            color: title_color,
            ..self.theme.text_style(TextRole::BodyStrong)
        };
        match pill.subtitle {
            Some(subtitle) => {
                let block = Rect::new(inner.x, rect.center().y - 29.0, inner.w, 58.0);
                let (top, bottom) = (
                    Rect::new(block.x, block.y, block.w, 32.0),
                    Rect::new(block.x, block.y + 32.0, block.w, 26.0),
                );
                self.text(top, title, Align::Start, pill.title);
                self.text(bottom, small, Align::Start, subtitle);
            }
            None => self.text(inner, title, Align::Start, pill.title),
        }
        response
    }

    /// A pill button. `primary` is liquid (the one action the screen
    /// offers: Connect); the others sit in a faint pool. Labels are Bold.
    pub fn liquid_button(&mut self, key: &str, rect: Rect, label: &str, primary: bool) -> Response {
        let id = self.id(key);
        let response = self.interact(id, rect);
        let radius = rect.h * 0.5;
        let color = if primary {
            self.liquid(rect, radius);
            if response.pressed && self.is_painting() {
                let shade = self.theme.text.with_alpha(24);
                self.canvas.fill_rounded_rect(rect, radius, shade);
            }
            self.theme.liquid_ink
        } else {
            if self.is_painting() {
                let alpha = if response.pressed {
                    44
                } else if response.hovered {
                    32
                } else {
                    20
                };
                let fill = self.theme.text.with_alpha(alpha);
                self.canvas.fill_rounded_rect(rect, radius, fill);
            }
            self.theme.text
        };
        let style = TextStyle {
            color,
            ..self.theme.text_style(TextRole::BodyStrong)
        };
        self.text(
            rect.inset_xy(radius * 0.6, 0.0),
            style,
            Align::Center,
            label,
        );
        response
    }

    /// A round core of liquid with three centered lines: a small one on
    /// top (the state), the title (the PC's name, made smaller until it
    /// fits) and a small one under it. The circle is as large as `rect`
    /// allows, centered in it. PC screen.
    pub fn liquid_core(&mut self, rect: Rect, overline: &str, title: &str, caption: &str) {
        if !self.is_painting() {
            return;
        }
        let diameter = rect.w.min(rect.h);
        let bounds = Rect::new(
            rect.center().x - diameter * 0.5,
            rect.center().y - diameter * 0.5,
            diameter,
            diameter,
        );
        let center = bounds.center();
        let shadow = self.theme.text.with_alpha(40);
        self.canvas
            .fill_circle(Point::new(center.x, center.y + 4.0), diameter * 0.5, shadow);
        self.liquid(bounds, diameter * 0.5);
        let ink = self.theme.liquid_ink;
        let small = TextStyle {
            color: ink,
            weight: crate::fonts::Weight::Bold,
            ..self.theme.text_style(TextRole::Small)
        };
        let width = diameter * 0.8;
        let mut big = TextStyle {
            color: ink,
            ..self.theme.text_style(TextRole::Value)
        };
        big.tabular = false;
        while big.size > 20.0 && self.fonts.measure(big, title) > width {
            big.size -= 2.0;
        }
        let title_h = big.size * 1.3;
        let line_h = small.size * 1.4;
        let gap = 6.0;
        let top = bounds.center().y - (title_h + (line_h + gap) * 2.0) * 0.5;
        let x = bounds.center().x - width * 0.5;
        let rows = [
            (Rect::new(x, top, width, line_h), small, overline),
            (Rect::new(x, top + line_h + gap, width, title_h), big, title),
            (
                Rect::new(x, top + line_h + gap * 2.0 + title_h, width, line_h),
                small,
                caption,
            ),
        ];
        for (line, style, text) in rows {
            self.text(line, style, Align::Center, text);
        }
    }

    /// Each appearance as a real drop of its own liquid with a droplet fused
    /// to it, its name under it. The chosen drop is full size and named in
    /// Bold, the others are smaller: no cards and no accent (HUD-8). One
    /// cell per appearance across `rect`, each one the target.
    pub fn appearance_drops(&mut self, key: &str, rect: Rect, selected: &mut usize) -> Response {
        let mut total = Response::default();
        let width = rect.w / Appearance::ALL.len() as f32;
        self.scope(key, |ui| {
            for (index, appearance) in Appearance::ALL.into_iter().enumerate() {
                let cell = Rect::new(rect.x + width * index as f32, rect.y, width, rect.h);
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
                let mut area = cell;
                let name = area.take_bottom(APPEARANCE_NAME);
                let scale = if chosen {
                    1.0
                } else if response.hovered {
                    APPEARANCE_HOVER
                } else {
                    APPEARANCE_REST
                };
                // The drop and its droplet span 1.64 sizes tall and 2.2 wide.
                let size = (area.h / 1.7).min(area.w / 2.4) * scale;
                let center = Point::new(area.center().x, area.center().y - size * 0.03);
                let main = (Point::new(center.x - size * 0.18, center.y), size * 0.82);
                let sub = (
                    Point::new(center.x + size * 0.86, center.y + size * 0.42),
                    size * 0.34,
                );
                // Contact shadow, so the light liquids hold on light plates.
                for (pad, alpha) in [(3.5_f32, 16_u8), (1.5, 26)] {
                    let shadow = Color::BLACK.with_alpha(alpha);
                    for (at, radius) in [main, sub] {
                        let at = Point::new(at.x, at.y + 1.5);
                        ui.canvas.fill_circle(at, radius + pad, shadow);
                    }
                }
                let mut field = GooField::new(size * 0.45);
                field.push(GooShape::circle(main.0, main.1));
                field.push(GooShape::circle(sub.0, sub.1));
                ui.canvas.goo(&field, &appearance.liquid());
                let style = if chosen {
                    ui.theme.text_style(TextRole::BodyStrong)
                } else {
                    let color = if response.hovered {
                        ui.theme.text
                    } else {
                        ui.theme.text_dim
                    };
                    TextStyle {
                        color,
                        ..ui.theme.text_style(TextRole::Body)
                    }
                };
                ui.text(name, style, Align::Center, appearance.name());
            }
        });
        total
    }

    /// Where the pointer drags widget `id`, during the interact pass.
    pub(super) fn drag_point(&self, id: super::WidgetId) -> Option<Point> {
        (self.pass == Pass::Interact && self.state.active == Some(id) && self.input.primary)
            .then_some(self.input.position)
            .flatten()
    }

    /// Sunken pool that holds liquid or a knob.
    fn pool(&mut self, rect: Rect) {
        self.pool_rounded(rect, rect.h.min(rect.w) * 0.5);
    }

    /// [`Self::pool`] with its own corner radius (Pulso's wave box).
    pub(super) fn pool_rounded(&mut self, rect: Rect, radius: f32) {
        if !self.is_painting() {
            return;
        }
        let text = self.theme.text;
        self.canvas
            .fill_rounded_rect(rect, radius, text.with_alpha(18));
        // Inner shadow along the top edge; only that band is shaded, the
        // gradient is transparent below it.
        let shadow = Gradient::linear(
            Point::new(rect.x, rect.y),
            Point::new(rect.x, rect.y + 8.0),
            &[text.with_alpha(28), text.with_alpha(0)],
        );
        let band = Rect::new(rect.x - 1.0, rect.y - 1.0, rect.w + 2.0, 10.0);
        let previous = self.canvas.set_clip(band.intersect(self.canvas.clip()));
        self.canvas.fill_rounded_rect_paint(rect, radius, shadow);
        self.canvas.set_clip(previous);
    }

    /// Lens liquid in `rect`: the gradient, a highlight near the light and
    /// the rim.
    pub(super) fn liquid(&mut self, rect: Rect, radius: f32) {
        if !self.is_painting() || rect.is_empty() {
            return;
        }
        let paint = self.liquid_paint(rect);
        self.canvas.fill_rounded_rect_paint(rect, radius, paint);
        let glare = Gradient::radial(
            Point::new(rect.x + rect.w * 0.3, rect.y + rect.h * 0.26),
            rect.h * 0.9,
            &[Color::WHITE.with_alpha(70), Color::WHITE.with_alpha(0)],
        );
        self.canvas.fill_rounded_rect_paint(rect, radius, glare);
        let rim = self.theme.liquid_rim;
        self.canvas.stroke_rounded_rect(rect, radius, RIM, rim);
    }

    /// The liquid gradient over `rect`, falling from top left to bottom
    /// right like the light on the drops.
    fn liquid_paint(&self, rect: Rect) -> Gradient {
        let slant = rect.h * 0.36;
        Gradient::linear(
            Point::new(rect.center().x - slant, rect.y),
            Point::new(rect.center().x + slant, rect.bottom()),
            &self.theme.liquid,
        )
    }

    /// Pale drop used as the knob of the toggle and the slider.
    fn knob(&mut self, center: Point, radius: f32) {
        let shadow = self.theme.text.with_alpha(45);
        self.canvas
            .fill_circle(Point::new(center.x, center.y + 2.5), radius, shadow);
        let paint = Gradient::radial(
            Point::new(center.x - radius * 0.32, center.y - radius * 0.44),
            radius * 1.5,
            &[Color::WHITE, KNOB, darken(KNOB, 0.12)],
        );
        self.canvas.fill_circle_paint(center, radius, paint);
    }
}

/// `value` as 0..1 of `min..max`.
pub(super) fn fraction(value: f32, min: f32, max: f32) -> f32 {
    if value.is_finite() && min.is_finite() && max.is_finite() && max > min {
        ((value - min) / (max - min)).clamp(0.0, 1.0)
    } else {
        0.0
    }
}

/// Sets `value` from a 0..1 position, snapped to `step`; true if it changed.
pub(super) fn set_from_fraction(value: &mut f32, t: f32, min: f32, max: f32, step: f32) -> bool {
    if !t.is_finite() || !min.is_finite() || !max.is_finite() || max <= min {
        return false;
    }
    let mut next = min + (max - min) * t.clamp(0.0, 1.0);
    if step.is_finite() && step > 0.0 {
        next = min + ((next - min) / step).round() * step;
    }
    let next = next.clamp(min, max);
    if !next.is_finite() {
        return false;
    }
    let changed = next != *value;
    *value = next;
    changed
}

/// Half the width of a circle of `radius` at `dy` from its center.
fn chord(radius: f32, dy: f32) -> f32 {
    (radius * radius - dy * dy).max(0.0).sqrt()
}

fn lighten(color: Color, amount: f32) -> Color {
    crate::paint::lerp_color(color, Color::WHITE.with_alpha(color.a), amount)
}

fn darken(color: Color, amount: f32) -> Color {
    crate::paint::lerp_color(color, Color::BLACK.with_alpha(color.a), amount)
}

#[cfg(test)]
mod tests {
    use crate::geom::{Point, Rect};
    use crate::ui::{Panel, PointerInput};
    use crate::{Appearance, Theme};

    fn at(x: f32, y: f32, primary: bool) -> PointerInput {
        PointerInput {
            position: Some(Point::new(x, y)),
            primary,
            scroll: 0.0,
        }
    }

    /// Runs `build` for a press and a release at `point`.
    fn click(panel: &mut Panel, point: Point, mut build: impl FnMut(&mut crate::Ui<'_>)) {
        for primary in [true, false] {
            panel.frame(at(point.x, point.y, primary), &mut build);
        }
    }

    /// Presses at `from`, moves to `to` holding, releases there.
    fn drag(panel: &mut Panel, from: Point, to: Point, mut build: impl FnMut(&mut crate::Ui<'_>)) {
        panel.frame(at(from.x, from.y, true), &mut build);
        panel.frame(at(to.x, to.y, true), &mut build);
        panel.frame(at(to.x, to.y, false), &mut build);
    }

    fn panel() -> Panel {
        Panel::new(800, 400, Theme::default()).unwrap()
    }

    const SELECT: Rect = Rect::new(20.0, 20.0, 600.0, 60.0);

    #[test]
    fn liquid_select_picks_the_clicked_option() {
        let mut panel = panel();
        let mut selected = 0;
        let mut changed = false;
        let options = ["Auto", "H.264", "HEVC"];
        let third = Point::new(SELECT.x + SELECT.w * 5.0 / 6.0, SELECT.center().y);
        click(&mut panel, third, |ui| {
            changed |= ui
                .liquid_select("codec", SELECT, &options, &mut selected)
                .changed;
        });
        assert_eq!(selected, 2);
        assert!(changed);
        // Clicking the chosen option again is not a change.
        changed = false;
        click(&mut panel, third, |ui| {
            changed |= ui
                .liquid_select("codec", SELECT, &options, &mut selected)
                .changed;
        });
        assert_eq!(selected, 2);
        assert!(!changed);
    }

    #[test]
    fn liquid_select_paints_the_choice_as_liquid() {
        let theme = Appearance::FrutigerAereo.theme();
        let mut panel = Panel::new(800, 400, theme).unwrap();
        let options = ["A", "B"];
        let mut first = 0;
        panel.frame(PointerInput::default(), |ui| {
            ui.liquid_select("s", SELECT, &options, &mut first);
        });
        let left = panel.canvas().pixel(60, 50);
        let right = panel.canvas().pixel(580, 50);
        assert_ne!(left, right, "only the chosen cell holds liquid");
    }

    #[test]
    fn appearance_drops_pick_the_clicked_drop_and_grow_it() {
        let rect = Rect::new(0.0, 0.0, 800.0, 160.0);
        let mut clicks = panel();
        let mut selected = 0;
        let mut changed = false;
        // On the name of the third appearance, below its drop.
        click(&mut clicks, Point::new(500.0, 150.0), |ui| {
            changed |= ui.appearance_drops("a", rect, &mut selected).changed;
        });
        assert_eq!(selected, 2);
        assert!(changed);
        // Width of the liquid on the middle row of each cell: the chosen
        // drop is the widest and no cell has a card behind it.
        let mut fresh = panel();
        let empty = fresh.canvas().pixel(5, 5);
        fresh.frame(PointerInput::default(), |ui| {
            ui.appearance_drops("a", rect, &mut selected);
        });
        let canvas = fresh.canvas();
        let y = 64;
        let widths: Vec<usize> = (0..4)
            .map(|cell| {
                (cell * 200..cell * 200 + 200)
                    .filter(|x| canvas.pixel(*x, y) != empty)
                    .count()
            })
            .collect();
        assert!(widths.iter().all(|w| *w > 40), "{widths:?}");
        assert!(widths[2] > widths[0] + 20, "{widths:?}");
        assert_eq!(widths[0], widths[3], "{widths:?}");
        assert_eq!(canvas.pixel(5, 5), empty);
    }

    #[test]
    fn drop_toggle_flips_on_click_anywhere_in_its_row() {
        let mut panel = panel();
        let row = Rect::new(20.0, 100.0, 360.0, 56.0);
        let mut value = false;
        // On the label, not the channel.
        let label = Point::new(row.right() - 20.0, row.center().y);
        click(&mut panel, label, |ui| {
            ui.drop_toggle("t", row, Some("Bitrate"), &mut value);
        });
        assert!(value);
        let channel = Point::new(row.x + 20.0, row.center().y);
        click(&mut panel, channel, |ui| {
            ui.drop_toggle("t", row, Some("Bitrate"), &mut value);
        });
        assert!(!value);
    }

    #[test]
    fn drop_toggle_lights_the_channel_with_the_accent_only_when_on() {
        let theme = Theme::default();
        let row = Rect::new(20.0, 100.0, 84.0, 56.0);
        let probe = (24, 128);
        let mut colors = Vec::new();
        for on in [false, true] {
            let mut panel = Panel::new(400, 300, theme).unwrap();
            let mut value = on;
            panel.frame(PointerInput::default(), |ui| {
                ui.drop_toggle("t", row, None, &mut value);
            });
            colors.push(panel.canvas().pixel(probe.0, probe.1));
        }
        let accent = theme.accent;
        let near = |p: [u8; 4]| {
            (i32::from(p[1]) - i32::from(accent.g)).abs() < 50
                && (i32::from(p[0]) - i32::from(accent.r)).abs() < 50
        };
        assert!(!near(colors[0]), "{:?}", colors[0]);
        assert!(near(colors[1]), "{:?}", colors[1]);
    }

    #[test]
    fn liquid_slider_follows_the_drag_and_snaps_to_its_step() {
        let mut panel = panel();
        let rect = Rect::new(20.0, 200.0, 600.0, 56.0);
        let mut value = 3.0_f32;
        // Track: the row minus the readout and gap, minus half a drop each end.
        let track_x = rect.x + 22.0;
        let track_w = rect.w - super::SLIDER_READOUT - 12.0 - 44.0;
        let start = Point::new(track_x + track_w / 3.0, rect.center().y);
        let end = Point::new(track_x + track_w * 0.83, rect.center().y);
        let mut changed = false;
        drag(&mut panel, start, end, |ui| {
            changed |= ui
                .liquid_slider("hold", rect, "", &mut value, 2.0, 5.0, 0.5)
                .changed;
        });
        assert!(changed);
        assert_eq!(value, 4.5);
        // Past the end clamps to the maximum.
        let beyond = Point::new(rect.x - 50.0, rect.center().y);
        drag(&mut panel, end, beyond, |ui| {
            ui.liquid_slider("hold", rect, "", &mut value, 2.0, 5.0, 0.5);
        });
        assert_eq!(value, 2.0);
    }

    #[test]
    fn level_drop_fills_with_a_vertical_drag_only_when_enabled() {
        let mut panel = panel();
        let rect = Rect::new(300.0, 20.0, 250.0, 250.0);
        let mut value = 50.0_f32;
        let center = rect.center();
        let near_top = Point::new(center.x, rect.y + rect.h * 0.1);
        drag(&mut panel, center, near_top, |ui| {
            ui.level_drop("vol", rect, "", &mut value, 150.0, 100.0, 5.0, true);
        });
        assert_eq!(value, 135.0);
        let low = Point::new(center.x, rect.bottom() - 2.0);
        drag(&mut panel, center, low, |ui| {
            ui.level_drop("vol", rect, "", &mut value, 150.0, 100.0, 5.0, false);
        });
        assert_eq!(value, 135.0, "disabled drop keeps its value");
    }

    #[test]
    fn level_drop_shows_the_level_and_empties_when_off() {
        let theme = Appearance::PinkBubblegum.theme();
        let rect = Rect::new(20.0, 20.0, 200.0, 200.0);
        let mut pixels = Vec::new();
        for enabled in [true, false] {
            let mut panel = Panel::new(300, 300, theme).unwrap();
            let mut value = 120.0;
            panel.frame(PointerInput::default(), |ui| {
                ui.level_drop("v", rect, "", &mut value, 150.0, 100.0, 5.0, enabled);
            });
            // Low in the drop (filled) and high (empty above 80 %).
            pixels.push((
                panel.canvas().pixel(120, 200),
                panel.canvas().pixel(120, 40),
            ));
        }
        let (on_low, on_high) = pixels[0];
        let (off_low, _) = pixels[1];
        assert_ne!(on_low, on_high, "liquid below the surface only");
        assert_ne!(on_low, off_low, "off drains the drop");
    }

    fn pill(status: &str) -> super::Pill<'_> {
        super::Pill {
            title: "DESKTOP",
            subtitle: Some("192.168.1.42"),
            status,
            tone: None,
        }
    }

    #[test]
    fn liquid_pill_clicks_only_when_enabled_and_shows_the_choice_as_liquid() {
        let mut panel = panel();
        let row = Rect::new(20.0, 20.0, 600.0, 76.0);
        let mut clicks = 0;
        for enabled in [true, false] {
            click(&mut panel, row.center(), |ui| {
                clicks += usize::from(
                    ui.liquid_pill("pc", row, pill("ok"), false, enabled)
                        .clicked,
                );
            });
        }
        assert_eq!(clicks, 1, "a disabled pill ignores the click");
        let theme = Appearance::FrutigerAereo.theme();
        let mut pixels = Vec::new();
        for chosen in [false, true] {
            let mut panel = Panel::new(800, 400, theme).unwrap();
            panel.frame(PointerInput::default(), |ui| {
                ui.liquid_pill("pc", row, pill("ok"), chosen, true);
            });
            pixels.push(panel.canvas().pixel(300, 90));
        }
        assert_ne!(pixels[0], pixels[1]);
    }

    #[test]
    fn liquid_button_clicks() {
        let mut panel = panel();
        let rect = Rect::new(20.0, 20.0, 220.0, 64.0);
        for primary in [true, false] {
            let mut clicked = false;
            click(&mut panel, rect.center(), |ui| {
                clicked |= ui.liquid_button("b", rect, "Connect", primary).clicked;
            });
            assert!(clicked);
        }
    }

    #[test]
    fn liquid_core_shrinks_a_long_title_to_fit_its_circle() {
        let mut panel = Panel::new(400, 400, Theme::default()).unwrap();
        let rect = Rect::new(50.0, 50.0, 300.0, 300.0);
        panel.frame(PointerInput::default(), |ui| {
            ui.liquid_core(rect, "Connected", "A-VERY-LONG-PC-NAME-HERE", "4.2 ms");
        });
        let canvas = panel.canvas();
        // Ink stays inside the circle: nothing outside its bounds but the
        // shadow below it.
        for x in 0..400 {
            assert_eq!(canvas.pixel(x, 20)[3], 0);
        }
        assert_ne!(canvas.pixel(200, 200)[3], 0);
    }

    #[test]
    fn disabled_level_drop_and_pill_ignore_hover_and_clicks() {
        let mut panel = panel();
        let drop_rect = Rect::new(20.0, 20.0, 200.0, 200.0);
        let pill_rect = Rect::new(260.0, 40.0, 400.0, 76.0);
        let mut level = 50.0;
        panel.frame(PointerInput::default(), |ui| {
            ui.level_drop("vol", drop_rect, "0 %", &mut level, 150.0, 100.0, 5.0, false);
            ui.liquid_pill("pc", pill_rect, pill("old"), false, false);
        });
        // Hovering and clicking disabled controls must not report hover/click or repaint.
        for point in [drop_rect.center(), pill_rect.center()] {
            let outcome = panel.frame(at(point.x, point.y, false), |ui| {
                let d = ui.level_drop("vol", drop_rect, "0 %", &mut level, 150.0, 100.0, 5.0, false);
                let p = ui.liquid_pill("pc", pill_rect, pill("old"), false, false);
                assert!(!d.hovered && !d.clicked && !p.hovered && !p.clicked);
            });
            assert!(!outcome.pointer_over_widget);
            assert!(!outcome.repainted);
        }
    }

    #[test]
    fn non_finite_inputs_do_not_corrupt_fraction_state() {
        let mut value = 75.0_f32;
        assert!(!super::set_from_fraction(&mut value, f32::NAN, 0.0, 100.0, 5.0));
        assert_eq!(value, 75.0);
        assert!(super::set_from_fraction(&mut value, 0.5, 0.0, 100.0, f32::INFINITY));
        assert_eq!(value, 50.0);
        assert_eq!(super::fraction(f32::NAN, 0.0, 100.0), 0.0);
    }
}
