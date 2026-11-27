//! «Instrumento» controls of the lens (HUD-4): stop scale, ruler,
//! proportional bars and the big readout. They are only used in the Imagen
//! screens (Stream and Pantalla), where what is set is the quality or the
//! amount of the picture.
//!
//! They keep the «Gota» language where something is chosen: the chosen stop
//! is a drop, the chosen bar holds liquid and the ruler fills with liquid up
//! to its needle. The accent is not used: nothing here is live (§3.3).

use super::gota::{fraction, set_from_fraction};
use super::{Response, Ui, RULE};
use crate::color::Color;
use crate::fonts::{Align, TextStyle};
use crate::geom::{Point, Rect};
use crate::theme::TextRole;

/// Height of a [`Ui::stop_scale`]: the stops and their labels.
pub const STOP_SCALE: f32 = 96.0;
/// Height of a [`Ui::ruler`]: needle, ticks and tick labels.
pub const RULER: f32 = 84.0;

/// Diameter of an empty stop and of the drop on the chosen one.
const STOP_RING: f32 = 30.0;
const STOP_DROP: f32 = 40.0;
/// Center of the stops below the top of the scale.
const STOP_LINE: f32 = 24.0;
/// Space kept at both ends of a ruler so its end labels fit.
const RULER_EDGE: f32 = 28.0;
/// Baseline of the ruler below its top, and the tick heights above it.
const RULER_BASE: f32 = 40.0;
const TICK_MINOR: f32 = 10.0;
const TICK_MAJOR: f32 = 20.0;
/// Height of the liquid band on the ruler's baseline.
const RULER_BAND: f32 = 10.0;
/// Width of the needle and size of its head.
const NEEDLE: f32 = 4.0;
const NEEDLE_HEAD: (f32, f32) = (20.0, 12.0);
/// Half the diagonal of the reference diamond.
const DIAMOND: f32 = 9.0;
/// Band of labels under bars and stops.
const LABEL_BAND: f32 = 36.0;
/// Space between proportional bars.
const BAR_GAP: f32 = 14.0;
/// Shortest bar, so the smallest size can still be aimed at.
const BAR_MIN: f32 = 14.0;
/// Space between a big figure and its unit.
const UNIT_GAP: f32 = 12.0;

/// Range and marks of a [`Ui::ruler`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RulerScale {
    pub min: f32,
    pub max: f32,
    /// What a drag snaps to.
    pub step: f32,
    /// Distance between short ticks.
    pub minor: f32,
    /// Long ticks with a figure fall on multiples of `major`.
    pub major: f32,
    /// A diamond on the baseline: what the preset recommends, or 100 %.
    pub reference: Option<f32>,
}

impl Ui<'_> {
    /// Ordered options as stops on a line, labels below; a drop sits on the
    /// chosen stop. For choices that go from less to more (quality preset,
    /// refresh rate). [`STOP_SCALE`] tall; each column is a target.
    pub fn stop_scale(
        &mut self,
        key: &str,
        rect: Rect,
        labels: &[&str],
        selected: &mut usize,
    ) -> Response {
        let mut total = Response::default();
        if labels.is_empty() {
            return total;
        }
        let width = rect.w / labels.len() as f32;
        let line_y = rect.y + STOP_LINE;
        if self.is_painting() && labels.len() > 1 {
            let from = rect.x + width * 0.5;
            let line = Rect::new(from, line_y - RULE * 0.5, rect.w - width, RULE);
            let color = self.theme.text.with_alpha(80);
            self.canvas.fill_rect(line, color);
        }
        self.scope(key, |ui| {
            let cell =
                |index: usize| Rect::new(rect.x + width * index as f32, rect.y, width, rect.h);
            let mut hovered_index = None;
            for index in 0..labels.len() {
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
            // The drop flows along the line to the new stop (HUD-9). Skip the
            // flow and drop when `*selected` is out of range (e.g. an unknown
            // refresh rate) so we never target an off-screen coordinate.
            let drop_pos = (*selected < labels.len()).then(|| {
                let id = ui.id("flow");
                let target = cell(*selected).center().x;
                let (x, speed) = ui.flow(id, target, rect);
                (x, speed, x == target)
            });
            if !ui.is_painting() {
                return;
            }
            let resting = drop_pos.is_some_and(|(_, _, rest)| rest);
            for (index, label) in labels.iter().enumerate() {
                let cell = cell(index);
                let chosen = *selected == index;
                let hovered = hovered_index == Some(index);
                let center = Point::new(cell.center().x, line_y);
                if !(chosen && resting) {
                    let r = STOP_RING * 0.5;
                    let ring = Rect::new(center.x - r, center.y - r, STOP_RING, STOP_RING);
                    // Opaque: the line must not show through the stop.
                    let plate = ui.theme.background.with_alpha(255);
                    ui.canvas.fill_circle(center, r, plate);
                    let color = if hovered {
                        ui.theme.text
                    } else {
                        ui.theme.text.with_alpha(80)
                    };
                    ui.canvas.stroke_rounded_rect(ring, r, RULE, color);
                }
                let text = Rect::new(cell.x, rect.bottom() - LABEL_BAND, cell.w, LABEL_BAND);
                let style = ui.choice_style(chosen, hovered);
                ui.text(text.inset_xy(6.0, 0.0), style, Align::Center, label);
            }
            if let Some((x, speed, _)) = drop_pos {
                // Stretched along the line by its speed, like a drop.
                let stretch = (speed.abs() / 3000.0).min(0.35);
                let (w, h) = (
                    STOP_DROP * (1.0 + stretch),
                    STOP_DROP * (1.0 - stretch * 0.4),
                );
                let shadow = ui.theme.text.with_alpha(40);
                if stretch > 0.0 {
                    let below = Rect::new(x - w * 0.5, line_y - h * 0.5 + 2.5, w, h);
                    ui.canvas.fill_rounded_rect(below, h * 0.5, shadow);
                } else {
                    let r = STOP_DROP * 0.5;
                    ui.canvas
                        .fill_circle(Point::new(x, line_y + 2.5), r, shadow);
                }
                let drop = Rect::new(x - w * 0.5, line_y - h * 0.5, w, h);
                ui.liquid(drop, h * 0.5);
            }
        });
        total
    }

    /// An amount on a ruler: ticks with figures, a needle at the value and
    /// liquid up to it, and a diamond at `scale.reference`. Drag anywhere
    /// on it. For picture and network amounts (bitrate, render scale); the
    /// value is written by the module above it. [`RULER`] tall.
    pub fn ruler(
        &mut self,
        key: &str,
        rect: Rect,
        value: &mut f32,
        scale: &RulerScale,
    ) -> Response {
        let id = self.id(key);
        let track = rect.inset_xy(RULER_EDGE, 0.0);
        let mut response = self.interact(id, rect);
        if let Some(point) = self.drag_point(id) {
            let t = (point.x - track.x) / track.w.max(1.0);
            response.changed = set_from_fraction(value, t, scale.min, scale.max, scale.step);
            self.changed |= response.changed;
        }
        if !self.is_painting() {
            return response;
        }
        let x_of = |v: f32| track.x + track.w * fraction(v, scale.min, scale.max);
        let base = rect.y + RULER_BASE;
        let faint = self.theme.text.with_alpha(80);
        let line = Rect::new(track.x, base - RULE * 0.5, track.w, RULE);
        self.canvas.fill_rect(line, faint);
        let filled = x_of(*value) - track.x;
        if filled > 0.0 {
            let band = Rect::new(
                track.x - RULER_BAND * 0.5,
                base - RULER_BAND * 0.5,
                filled + RULER_BAND,
                RULER_BAND,
            );
            self.liquid(band, RULER_BAND * 0.5);
        }
        let label_style = self.theme.text_style(TextRole::Dim).tabular();
        let label_top = base + RULER_BAND * 0.5 + 8.0;
        let labels = Rect::new(
            rect.x,
            label_top,
            rect.w,
            (rect.bottom() - label_top).max(0.0),
        );
        for tick in ticks(scale) {
            let x = x_of(tick.value).round();
            let height = if tick.major { TICK_MAJOR } else { TICK_MINOR };
            let color = if tick.major {
                self.theme.text_dim
            } else {
                self.theme.text.with_alpha(80)
            };
            let mark = Rect::new(x - RULE * 0.5, base - height, RULE, height);
            self.canvas.fill_rect(mark, color);
            if tick.major {
                let text = tick_label(tick.value, scale.major);
                let cell = Rect::new(x - 40.0, labels.y, 80.0, labels.h);
                self.text(cell, label_style, Align::Center, &text);
            }
        }
        if let Some(reference) = scale.reference {
            let center = Point::new(x_of(reference), base);
            let plate = self.theme.background.with_alpha(255);
            self.diamond(center, DIAMOND + 2.0, plate);
            self.diamond(center, DIAMOND, self.theme.text);
        }
        let x = x_of(*value);
        let grow = if response.pressed || response.hovered {
            2.0
        } else {
            0.0
        };
        let (head_w, head_h) = (NEEDLE_HEAD.0 + grow * 2.0, NEEDLE_HEAD.1 + grow);
        let top = rect.y + 2.0;
        let color = self.theme.text;
        let needle = Rect::new(
            x - NEEDLE * 0.5,
            top + head_h - 1.0,
            NEEDLE,
            base + RULER_BAND * 0.5 + 2.0 - top - head_h,
        );
        self.canvas.fill_rounded_rect(needle, NEEDLE * 0.5, color);
        let head = [
            Point::new(x - head_w * 0.5, top),
            Point::new(x + head_w * 0.5, top),
            Point::new(x, top + head_h),
        ];
        self.canvas.fill_polygon(&head, color);
        response
    }

    /// Sizes as bars whose heights are proportional to `items`' fractions
    /// (pixels sent against the native size), labels below; the chosen bar
    /// holds liquid. For the desktop resolution. Each column is a target.
    pub fn size_bars(
        &mut self,
        key: &str,
        rect: Rect,
        items: &[(&str, f32)],
        selected: &mut usize,
    ) -> Response {
        let mut total = Response::default();
        if items.is_empty() {
            return total;
        }
        let count = items.len() as f32;
        let width = ((rect.w - BAR_GAP * (count - 1.0)) / count).max(0.0);
        let area = Rect::new(rect.x, rect.y, rect.w, (rect.h - LABEL_BAND - 8.0).max(0.0));
        self.scope(key, |ui| {
            for (index, (label, size)) in items.iter().enumerate() {
                let x = rect.x + (width + BAR_GAP) * index as f32;
                let cell = Rect::new(x, rect.y, width, rect.h);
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
                let height = (area.h * size.clamp(0.0, 1.0)).max(BAR_MIN).min(area.h);
                let bar = Rect::new(x, area.bottom() - height, width, height);
                let radius = 8.0_f32.min(height * 0.5);
                if chosen {
                    ui.liquid(bar, radius);
                } else {
                    let color = if response.hovered {
                        ui.theme.text
                    } else {
                        ui.theme.text.with_alpha(80)
                    };
                    ui.canvas.stroke_rounded_rect(bar, radius, RULE, color);
                }
                let text = Rect::new(x, rect.bottom() - LABEL_BAND, width, LABEL_BAND);
                let style = ui.choice_style(chosen, response.hovered);
                ui.text(text, style, Align::Center, label);
            }
        });
        total
    }

    /// The figure a screen is about, large (Hero), with its unit after it
    /// in the dim body style on the same baseline: «1824 × 2048 per eye»,
    /// «90 Hz». `align` places the pair in `rect`.
    pub fn big_readout(&mut self, rect: Rect, figure: &str, unit: Option<&str>, align: Align) {
        if !self.is_painting() || rect.is_empty() {
            return;
        }
        let figure_style = self.theme.text_style(TextRole::Hero);
        let unit_style = TextStyle {
            color: self.theme.text_dim,
            ..self.theme.text_style(TextRole::Body)
        };
        let figure_w = self.fonts.measure(figure_style, figure).min(rect.w);
        let remaining = rect.w - figure_w;
        let show_unit = unit.filter(|_| remaining > UNIT_GAP);
        let unit_w = show_unit
            .map_or(0.0, |unit| self.fonts.measure(unit_style, unit) + UNIT_GAP)
            .min(remaining);
        let start = match align {
            Align::Start => rect.x,
            Align::Center => rect.x + (rect.w - figure_w - unit_w) * 0.5,
            Align::End => rect.right() - figure_w - unit_w,
        };
        let figure_rect = Rect::new(start, rect.y, figure_w, rect.h);
        self.text(figure_rect, figure_style, Align::Start, figure);
        if let Some(unit) = show_unit {
            // Text is centered on its cap height: the smaller unit moves
            // down by half the difference to share the figure's baseline.
            let figure_cap = self.fonts.line_metrics(figure_style).cap_height;
            let unit_cap = self.fonts.line_metrics(unit_style).cap_height;
            let unit_rect = Rect::new(
                figure_rect.right() + UNIT_GAP,
                rect.y + (figure_cap - unit_cap) * 0.5,
                (unit_w - UNIT_GAP).max(0.0),
                rect.h,
            );
            self.text(unit_rect, unit_style, Align::Start, unit);
        }
    }

    /// Label style of an option: Bold in the text color when chosen,
    /// Medium and dim otherwise (the text color under the pointer).
    fn choice_style(&self, chosen: bool, hovered: bool) -> TextStyle {
        if chosen {
            self.theme.text_style(TextRole::BodyStrong)
        } else {
            let color = if hovered {
                self.theme.text
            } else {
                self.theme.text_dim
            };
            TextStyle {
                color,
                ..self.theme.text_style(TextRole::Body)
            }
        }
    }

    fn diamond(&mut self, center: Point, half: f32, color: Color) {
        let points = [
            Point::new(center.x, center.y - half),
            Point::new(center.x + half, center.y),
            Point::new(center.x, center.y + half),
            Point::new(center.x - half, center.y),
        ];
        self.canvas.fill_polygon(&points, color);
    }
}

struct Tick {
    value: f32,
    major: bool,
}

/// The ticks of `scale`, every `minor` from `min`; long ones on multiples
/// of `major`.
fn ticks(scale: &RulerScale) -> Vec<Tick> {
    if !scale.min.is_finite()
        || !scale.max.is_finite()
        || !scale.minor.is_finite()
        || scale.minor <= 0.0
        || scale.max <= scale.min
    {
        return Vec::new();
    }
    // Ticks fall on multiples of `minor`, so a range that starts at 1 or
    // 2 still has its figures on round values.
    let first = (scale.min / scale.minor - 1e-3).ceil() * scale.minor;
    if first > scale.max + scale.minor * 1e-3 {
        return Vec::new();
    }
    let count = ((scale.max - first) / scale.minor + 1e-3).floor() as usize;
    (0..=count.min(200))
        .map(|index| {
            let value = first + scale.minor * index as f32;
            let major = scale.major.is_finite() && scale.major > 0.0 && {
                let ratio = value / scale.major;
                (ratio - ratio.round()).abs() < 1e-3
            };
            Tick { value, major }
        })
        .collect()
}

/// Figure of a long tick: whole numbers when `major` is whole, one
/// decimal (with a point, in both languages) otherwise.
fn tick_label(value: f32, major: f32) -> String {
    let value = if value.abs() < 1e-6 { 0.0 } else { value };
    if major.fract() == 0.0 {
        format!("{value:.0}")
    } else {
        format!("{value:.1}")
    }
}

#[cfg(test)]
mod tests {
    use super::{RulerScale, RULER, STOP_SCALE};
    use crate::fonts::Align;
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

    fn click(panel: &mut Panel, point: Point, mut build: impl FnMut(&mut crate::Ui<'_>)) {
        for primary in [true, false] {
            panel.frame(at(point.x, point.y, primary), &mut build);
        }
    }

    fn drag(panel: &mut Panel, from: Point, to: Point, mut build: impl FnMut(&mut crate::Ui<'_>)) {
        panel.frame(at(from.x, from.y, true), &mut build);
        panel.frame(at(to.x, to.y, true), &mut build);
        panel.frame(at(to.x, to.y, false), &mut build);
    }

    const SCALE: Rect = Rect::new(20.0, 20.0, 600.0, STOP_SCALE);
    const BITRATE: RulerScale = RulerScale {
        min: 10.0,
        max: 200.0,
        step: 5.0,
        minor: 10.0,
        major: 50.0,
        reference: Some(70.0),
    };

    #[test]
    fn stop_scale_picks_the_clicked_stop_label_or_drop() {
        let mut panel = Panel::new(800, 400, Theme::default()).unwrap();
        let labels = ["Low", "Medium", "High"];
        let mut selected = 0;
        let mut changed = false;
        // On the third label, under the line.
        let label = Point::new(SCALE.x + SCALE.w * 5.0 / 6.0, SCALE.bottom() - 10.0);
        click(&mut panel, label, |ui| {
            changed |= ui.stop_scale("p", SCALE, &labels, &mut selected).changed;
        });
        assert_eq!(selected, 2);
        assert!(changed);
        changed = false;
        let stop = Point::new(SCALE.x + SCALE.w / 2.0, SCALE.y + 24.0);
        click(&mut panel, stop, |ui| {
            changed |= ui.stop_scale("p", SCALE, &labels, &mut selected).changed;
        });
        assert_eq!(selected, 1);
        assert!(changed);
        changed = false;
        click(&mut panel, stop, |ui| {
            changed |= ui.stop_scale("p", SCALE, &labels, &mut selected).changed;
        });
        assert!(!changed, "the chosen stop again is not a change");
    }

    #[test]
    fn stop_scale_puts_a_drop_on_the_chosen_stop_only() {
        let theme = Appearance::CreamBubbles.theme();
        let mut panel = Panel::new(800, 400, theme).unwrap();
        let mut selected = 1;
        panel.frame(PointerInput::default(), |ui| {
            ui.stop_scale("p", SCALE, &["A", "B", "C"], &mut selected);
        });
        // Centers of the first (empty ring) and second (drop) stops.
        let empty = panel.canvas().pixel(120, 44);
        let drop = panel.canvas().pixel(320, 44);
        assert_ne!(empty, drop);
        // Inside the empty ring, but off its stroke, is the plate.
        let bg = theme.background;
        assert_eq!(empty, [bg.r, bg.g, bg.b, 255]);
    }

    #[test]
    fn ruler_follows_the_drag_snaps_and_clamps() {
        let mut panel = Panel::new(800, 400, Theme::default()).unwrap();
        let rect = Rect::new(20.0, 100.0, 656.0, RULER);
        // Track: 600 px from x = 48; 190 Mbps across it.
        let x_of = |v: f32| 48.0 + 600.0 * (v - 10.0) / 190.0;
        let mut value = 70.0_f32;
        let from = Point::new(x_of(70.0), rect.y + 40.0);
        let to = Point::new(x_of(133.0), rect.y + 40.0);
        let mut changed = false;
        drag(&mut panel, from, to, |ui| {
            changed |= ui.ruler("mbps", rect, &mut value, &BITRATE).changed;
        });
        assert!(changed);
        assert_eq!(value, 135.0, "snaps to 5 Mbps");
        let past = Point::new(rect.right() + 80.0, rect.y + 40.0);
        drag(&mut panel, to, past, |ui| {
            ui.ruler("mbps", rect, &mut value, &BITRATE);
        });
        assert_eq!(value, 200.0);
        // A click on a figure jumps there.
        let fifty = Point::new(x_of(50.0), rect.bottom() - 6.0);
        click(&mut panel, fifty, |ui| {
            ui.ruler("mbps", rect, &mut value, &BITRATE);
        });
        assert_eq!(value, 50.0);
    }

    #[test]
    fn ruler_ticks_are_long_on_multiples_of_major() {
        let ticks = super::ticks(&BITRATE);
        assert_eq!(ticks.len(), 20);
        let majors: Vec<f32> = ticks.iter().filter(|t| t.major).map(|t| t.value).collect();
        assert_eq!(majors, [50.0, 100.0, 150.0, 200.0]);
        let hold = RulerScale {
            min: 2.0,
            max: 5.0,
            step: 0.5,
            minor: 0.5,
            major: 1.0,
            reference: None,
        };
        let ticks = super::ticks(&hold);
        assert_eq!(ticks.len(), 7);
        assert_eq!(ticks.iter().filter(|t| t.major).count(), 4);
        // A range from 1 keeps its ticks and figures on round values.
        let from_one = RulerScale {
            min: 1.0,
            max: 100.0,
            step: 1.0,
            minor: 4.0,
            major: 20.0,
            reference: None,
        };
        let ticks = super::ticks(&from_one);
        assert_eq!(ticks.first().map(|t| t.value), Some(4.0));
        let majors: Vec<f32> = ticks.iter().filter(|t| t.major).map(|t| t.value).collect();
        assert_eq!(majors, [20.0, 40.0, 60.0, 80.0, 100.0]);
        assert_eq!(super::tick_label(3.0, 1.0), "3");
        assert_eq!(super::tick_label(2.5, 0.5), "2.5");
    }

    #[test]
    fn ruler_fills_with_liquid_up_to_the_needle() {
        let theme = Appearance::FrutigerAereo.theme();
        let rect = Rect::new(20.0, 20.0, 656.0, RULER);
        let mut panel = Panel::new(800, 200, theme).unwrap();
        let mut value = 105.0;
        panel.frame(PointerInput::default(), |ui| {
            ui.ruler("mbps", rect, &mut value, &BITRATE);
        });
        // On the baseline, left of the needle (x 348) and right of it.
        let base = 60;
        let filled = panel.canvas().pixel(200, base);
        let empty = panel.canvas().pixel(560, base);
        assert_ne!(filled, empty);
        let liquid = theme.liquid[1];
        let near = |p: [u8; 4], c: crate::Color| {
            (i32::from(p[0]) - i32::from(c.r)).abs() < 40
                && (i32::from(p[2]) - i32::from(c.b)).abs() < 40
        };
        assert!(near(filled, liquid), "{filled:?}");
    }

    #[test]
    fn size_bars_are_proportional_and_pick_on_click() {
        let theme = Theme::default();
        let mut panel = Panel::new(800, 400, theme).unwrap();
        let rect = Rect::new(20.0, 20.0, 600.0, 200.0);
        let items = [("Native", 1.0), ("720p", 0.36)];
        let mut selected = 0;
        // Above the short bar, still inside its column.
        let column = Point::new(rect.right() - 40.0, rect.y + 10.0);
        let mut changed = false;
        click(&mut panel, column, |ui| {
            changed |= ui.size_bars("res", rect, &items, &mut selected).changed;
        });
        assert_eq!(selected, 1);
        assert!(changed);
        let mut selected = 1;
        panel.frame(PointerInput::default(), |ui| {
            ui.size_bars("res", rect, &items, &mut selected);
        });
        // The short bar's top edge is near the bottom: its column is plate
        // above it, while the native bar's edge runs the whole height.
        let canvas = panel.canvas();
        let native_edge = canvas.pixel(21, 60);
        let short_edge = canvas.pixel(327, 60);
        assert_ne!(native_edge, short_edge);
    }

    #[test]
    fn big_readout_puts_figure_and_unit_on_one_baseline() {
        let theme = Theme::default();
        let mut panel = Panel::new(600, 200, theme).unwrap();
        let rect = Rect::new(20.0, 20.0, 560.0, 120.0);
        let mut figure_w = 0.0;
        panel.frame(PointerInput::default(), |ui| {
            ui.big_readout(rect, "90", Some("Hz"), Align::Start);
            figure_w = ui
                .fonts
                .measure(theme.text_style(crate::TextRole::Hero), "90");
        });
        let figure_end = 20 + figure_w.round() as u32;
        let canvas = panel.canvas();
        let bg = canvas.pixel(2, 2);
        // Lowest row with ink in the figure's columns and in the unit's.
        let lowest = |x0: u32, x1: u32| {
            (0..200)
                .rev()
                .find(|&y| (x0..x1).any(|x| canvas.pixel(x, y) != bg))
                .unwrap()
        };
        let figure = lowest(20, figure_end - 4);
        let unit = lowest(figure_end + 8, 300);
        assert!(figure.abs_diff(unit) <= 1, "figure {figure}, unit {unit}");
    }

    #[test]
    fn stop_scale_with_out_of_range_selection_does_not_overflow_flow() {
        let mut panel = Panel::new(600, 200, Theme::default()).unwrap();
        let rect = Rect::new(20.0, 20.0, 480.0, STOP_SCALE);
        let labels = ["72", "90", "120"];
        let mut selected = usize::MAX;
        panel.set_time(0.0);
        panel.frame(PointerInput::default(), |ui| {
            ui.stop_scale("hz", rect, &labels, &mut selected);
        });
        assert!(!panel.animating());
        // Picking a valid stop afterwards must start settled at that stop
        // without a multi-second runaway animation from usize::MAX.
        selected = 1;
        panel.set_time(0.1);
        panel.invalidate();
        panel.frame(PointerInput::default(), |ui| {
            ui.stop_scale("hz", rect, &labels, &mut selected);
        });
        assert!(!panel.animating());
    }

    #[test]
    fn ticks_skip_out_of_range_and_non_finite_scales() {
        let empty = super::ticks(&RulerScale {
            min: 1.0,
            max: 3.0,
            step: 1.0,
            minor: 5.0,
            major: 5.0,
            reference: None,
        });
        assert!(empty.is_empty());
        let nan = super::ticks(&RulerScale {
            min: f32::NAN,
            max: 10.0,
            step: 1.0,
            minor: 1.0,
            major: 5.0,
            reference: None,
        });
        assert!(nan.is_empty());
        assert_eq!(super::tick_label(-0.0, 10.0), "0");
    }
}
