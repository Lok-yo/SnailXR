//! Own vector icons, drawn with canvas primitives (the fonts have no
//! symbols). Every icon fits a `size`-pixel square around its center, uses
//! the same stroke weight (`size / 10`, at least 2 px) and round caps, so a
//! set reads as one family at any scale. Shapes are pure geometry: they look
//! the same in every appearance, only the color changes.
//!
//! Menu «Rocío» drops (plan `BUBBLE_MENU_ROCIO_PLAN.md`, §3.1): PC core,
//! image, desktop, audio, pulse and settings. Controller watch (§5): monitor,
//! battery and bolt. Plus recenter, power, controller and the appearance drop.

use crate::canvas::Canvas;
use crate::color::Color;
use crate::geom::{Point, Rect};
use crate::math;
use crate::theme::Theme;

/// Icons drawn with canvas primitives.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum Icon {
    Backspace,
    Close,
    ArrowLeft,
    Check,
    /// «Núcleo PC» drop: tower with drive slots and power light.
    Pc,
    /// «Imagen» drop: picture frame with sun and hills.
    Image,
    /// «Escritorio» drop: monitor on a stand with two windows.
    Desktop,
    /// «Audio» drop: speaker with two waves.
    Audio,
    /// «Pulso» drop: heartbeat line.
    Pulse,
    /// «Ajustes» drop: eight-tooth gear.
    Settings,
    /// Watch «Monitor» button: bare screen on a short stand.
    Monitor,
    /// Charging bolt.
    Bolt,
    /// Recenter: ring with center dot and four ticks.
    Recenter,
    /// Power: open ring with a bar.
    Power,
    /// Controller (controller batteries, watch hand): gamepad with a
    /// d-pad and two buttons.
    Controller,
    /// Appearance setting: a liquid drop.
    Drop,
    /// Virtual keyboard bubble: rounded keyboard body with key rows and spacebar.
    Keyboard,
    /// «Streamers» bubble (RFC-0010): a dot with two waves on each side.
    Broadcast,
    /// Save-clip button: a filled dot inside a ring (record).
    Clip,
}

impl Icon {
    pub const ALL: [Self; 19] = [
        Self::Backspace,
        Self::Close,
        Self::ArrowLeft,
        Self::Check,
        Self::Pc,
        Self::Image,
        Self::Desktop,
        Self::Audio,
        Self::Pulse,
        Self::Settings,
        Self::Monitor,
        Self::Bolt,
        Self::Recenter,
        Self::Power,
        Self::Controller,
        Self::Drop,
        Self::Keyboard,
        Self::Broadcast,
        Self::Clip,
    ];
}

/// Stroke weight shared by every icon of `size` pixels.
pub fn icon_stroke(size: f32) -> f32 {
    (size * 0.1).max(2.0)
}

/// Draws `icon` centered at `center` within a `size`-pixel square.
pub fn draw_icon(canvas: &mut Canvas, icon: Icon, center: Point, size: f32, color: Color) {
    if size <= 0.0 || !size.is_finite() {
        return;
    }
    let s = size * 0.5;
    let stroke = icon_stroke(size);
    let p = |x: f32, y: f32| Point::new(center.x + x * s, center.y + y * s);
    // Rectangle from unit-space corners.
    let r = |x0: f32, y0: f32, x1: f32, y1: f32| {
        Rect::new(
            center.x + x0 * s,
            center.y + y0 * s,
            (x1 - x0) * s,
            (y1 - y0) * s,
        )
    };
    let polyline = |canvas: &mut Canvas, points: &[(f32, f32)]| {
        for pair in points.windows(2) {
            canvas.line(
                p(pair[0].0, pair[0].1),
                p(pair[1].0, pair[1].1),
                stroke,
                color,
            );
        }
    };
    match icon {
        Icon::Backspace => {
            // Key outline pointing left with an × inside.
            let outline = [
                p(-1.0, 0.0),
                p(-0.45, -0.7),
                p(1.0, -0.7),
                p(1.0, 0.7),
                p(-0.45, 0.7),
            ];
            for i in 0..outline.len() {
                canvas.line(outline[i], outline[(i + 1) % outline.len()], stroke, color);
            }
            canvas.line(p(0.05, -0.3), p(0.65, 0.3), stroke, color);
            canvas.line(p(0.05, 0.3), p(0.65, -0.3), stroke, color);
        }
        Icon::Close => {
            canvas.line(p(-0.7, -0.7), p(0.7, 0.7), stroke, color);
            canvas.line(p(-0.7, 0.7), p(0.7, -0.7), stroke, color);
        }
        Icon::ArrowLeft => {
            canvas.line(p(-0.8, 0.0), p(0.8, 0.0), stroke, color);
            canvas.line(p(-0.8, 0.0), p(-0.2, -0.6), stroke, color);
            canvas.line(p(-0.8, 0.0), p(-0.2, 0.6), stroke, color);
        }
        Icon::Check => {
            canvas.line(p(-0.75, 0.05), p(-0.2, 0.6), stroke, color);
            canvas.line(p(-0.2, 0.6), p(0.8, -0.55), stroke, color);
        }
        Icon::Pc => {
            canvas.stroke_rounded_rect(r(-0.58, -0.92, 0.58, 0.92), 0.2 * s, stroke, color);
            polyline(canvas, &[(-0.22, -0.48), (0.22, -0.48)]);
            polyline(canvas, &[(-0.22, -0.18), (0.22, -0.18)]);
            canvas.fill_circle(p(0.0, 0.46), stroke * 0.9, color);
        }
        Icon::Image => {
            canvas.stroke_rounded_rect(r(-0.92, -0.74, 0.92, 0.74), 0.2 * s, stroke, color);
            canvas.fill_circle(p(0.38, -0.24), 0.15 * s, color);
            polyline(
                canvas,
                &[
                    (-0.6, 0.42),
                    (-0.18, -0.06),
                    (0.14, 0.28),
                    (0.34, 0.1),
                    (0.6, 0.42),
                ],
            );
        }
        Icon::Desktop => {
            canvas.stroke_rounded_rect(r(-0.95, -0.82, 0.95, 0.46), 0.16 * s, stroke, color);
            canvas.fill_rounded_rect(r(-0.62, -0.5, -0.08, 0.14), 0.08 * s, color);
            canvas.fill_rounded_rect(r(0.06, -0.5, 0.62, -0.12), 0.08 * s, color);
            polyline(canvas, &[(0.0, 0.46), (0.0, 0.8)]);
            polyline(canvas, &[(-0.42, 0.84), (0.42, 0.84)]);
        }
        Icon::Audio => {
            let cone = [
                (-0.9, -0.28),
                (-0.5, -0.28),
                (-0.06, -0.72),
                (-0.06, 0.72),
                (-0.5, 0.28),
                (-0.9, 0.28),
            ];
            canvas.fill_polygon(&cone.map(|(x, y)| p(x, y)), color);
            let wave = p(0.0, 0.0);
            canvas.stroke_arc(wave, 0.42 * s, stroke, 0.16, 0.18, color);
            canvas.stroke_arc(wave, 0.78 * s, stroke, 0.14, 0.22, color);
        }
        Icon::Pulse => polyline(
            canvas,
            &[
                (-0.95, 0.06),
                (-0.48, 0.06),
                (-0.26, -0.56),
                (0.04, 0.66),
                (0.28, -0.22),
                (0.44, 0.06),
                (0.95, 0.06),
            ],
        ),
        Icon::Settings => {
            canvas.stroke_arc(center, 0.44 * s, stroke * 1.25, 0.0, 1.0, color);
            for tooth in 0..8 {
                let (sin, cos) = math::sin_cos_turns(tooth as f32 / 8.0);
                canvas.line(
                    p(0.6 * sin, -0.6 * cos),
                    p(0.84 * sin, -0.84 * cos),
                    stroke * 1.7,
                    color,
                );
            }
        }
        Icon::Monitor => {
            canvas.stroke_rounded_rect(r(-0.92, -0.72, 0.92, 0.5), 0.16 * s, stroke, color);
            polyline(canvas, &[(0.0, 0.5), (0.0, 0.78)]);
            polyline(canvas, &[(-0.36, 0.82), (0.36, 0.82)]);
        }
        Icon::Bolt => {
            let bolt = [
                (0.18, -0.95),
                (-0.56, 0.12),
                (-0.06, 0.12),
                (-0.2, 0.95),
                (0.56, -0.16),
                (0.06, -0.16),
            ];
            canvas.fill_polygon(&bolt.map(|(x, y)| p(x, y)), color);
        }
        Icon::Recenter => {
            canvas.stroke_arc(center, 0.5 * s, stroke, 0.0, 1.0, color);
            canvas.fill_circle(center, 0.14 * s, color);
            polyline(canvas, &[(0.0, -0.66), (0.0, -0.94)]);
            polyline(canvas, &[(0.0, 0.66), (0.0, 0.94)]);
            polyline(canvas, &[(-0.66, 0.0), (-0.94, 0.0)]);
            polyline(canvas, &[(0.66, 0.0), (0.94, 0.0)]);
        }
        Icon::Power => {
            canvas.stroke_arc(p(0.0, 0.08), 0.7 * s, stroke, 0.09, 0.82, color);
            polyline(canvas, &[(0.0, -0.94), (0.0, -0.12)]);
        }
        Icon::Controller => {
            canvas.stroke_rounded_rect(r(-0.95, -0.5, 0.95, 0.52), 0.42 * s, stroke, color);
            polyline(canvas, &[(-0.62, 0.0), (-0.22, 0.0)]);
            polyline(canvas, &[(-0.42, -0.2), (-0.42, 0.2)]);
            canvas.fill_circle(p(0.34, -0.1), stroke * 0.85, color);
            canvas.fill_circle(p(0.58, 0.14), stroke * 0.85, color);
        }
        Icon::Drop => canvas.fill_polygon(&drop_outline(center, s), color),
        Icon::Keyboard => {
            canvas.stroke_rounded_rect(r(-0.92, -0.62, 0.92, 0.62), 0.18 * s, stroke, color);
            let key_r = 0.05 * s;
            for row_y in [-0.28_f32, 0.0] {
                for col_x in [-0.52_f32, -0.175, 0.175, 0.52] {
                    canvas.fill_rounded_rect(
                        r(col_x - 0.10, row_y - 0.08, col_x + 0.10, row_y + 0.08),
                        key_r,
                        color,
                    );
                }
            }
            // Spacebar row.
            canvas.fill_rounded_rect(r(-0.48, 0.20, 0.48, 0.36), key_r, color);
        }
        Icon::Broadcast => {
            canvas.fill_circle(p(0.0, 0.0), 0.2 * s, color);
            for (radius, sweep) in [(0.5_f32, 0.2_f32), (0.86, 0.22)] {
                // Right waves around 3 o'clock, left around 9 o'clock.
                canvas.stroke_arc(
                    p(0.0, 0.0),
                    radius * s,
                    stroke,
                    0.25 - sweep * 0.5,
                    sweep,
                    color,
                );
                canvas.stroke_arc(
                    p(0.0, 0.0),
                    radius * s,
                    stroke,
                    0.75 - sweep * 0.5,
                    sweep,
                    color,
                );
            }
        }
        Icon::Clip => {
            canvas.stroke_arc(p(0.0, 0.0), 0.82 * s, stroke, 0.0, 1.0, color);
            canvas.fill_circle(p(0.0, 0.0), 0.46 * s, color);
        }
    }
}

/// Teardrop pointing up: a circle and its two tangents to the tip.
fn drop_outline(center: Point, s: f32) -> [Point; 34] {
    const STEPS: usize = 32;
    let (cx, cy, radius, tip) = (center.x, center.y + 0.24 * s, 0.62 * s, center.y - 0.95 * s);
    let distance = cy - tip;
    let cos = radius / distance;
    let sin = (1.0 - cos * cos).sqrt();
    // Tangent points sit at ±φ from 12 o'clock; the arc goes clockwise
    // around the bottom from +φ to −φ.
    let phi = math::atan2(sin, cos) / core::f32::consts::TAU;
    let mut points = [Point::default(); STEPS + 2];
    points[0] = Point::new(cx, tip);
    for step in 0..=STEPS {
        let turns = phi + (1.0 - 2.0 * phi) * step as f32 / STEPS as f32;
        let (sin, cos) = math::sin_cos_turns(turns);
        points[step + 1] = Point::new(cx + radius * sin, cy - radius * cos);
    }
    points
}

/// Battery level color: theme accent above 30 %, warning from 15 % to
/// 30 %, danger below 15 % (plan §5.1).
pub fn battery_color(theme: &Theme, level: f32) -> Color {
    if level > 0.30 {
        theme.accent
    } else if level >= 0.15 {
        theme.warning
    } else {
        theme.danger
    }
}

/// Horizontal battery: outline and terminal in `color`, the charge (`level`
/// in `0..=1`) in `fill`, and a bolt cut-out when `charging`.
pub fn draw_battery(
    canvas: &mut Canvas,
    center: Point,
    size: f32,
    level: f32,
    charging: bool,
    color: Color,
    fill: Color,
) {
    if size <= 0.0 || !size.is_finite() {
        return;
    }
    let s = size * 0.5;
    let stroke = icon_stroke(size);
    let body = Rect::new(center.x - 0.92 * s, center.y - 0.5 * s, 1.72 * s, s);
    canvas.stroke_rounded_rect(body, 0.2 * s, stroke, color);
    canvas.fill_rounded_rect(
        Rect::new(
            body.right() + stroke * 0.4,
            center.y - 0.2 * s,
            0.14 * s,
            0.4 * s,
        ),
        0.07 * s,
        color,
    );
    let inner = body.inset(stroke * 1.6);
    let level = level.clamp(0.0, 1.0);
    if level > 0.0 {
        let charge = Rect::new(inner.x, inner.y, inner.w * level, inner.h);
        canvas.fill_rounded_rect(charge, 0.08 * s, fill);
    }
    if charging {
        draw_icon(
            canvas,
            Icon::Bolt,
            Point::new(body.center().x, center.y),
            s * 0.9,
            color,
        );
    }
}

/// Level ring for the watch battery bubble: a full `track` ring, the level
/// arc clockwise from 12 o'clock in `fill`, and a bolt in the middle when
/// charging.
#[allow(clippy::too_many_arguments)]
pub fn draw_battery_ring(
    canvas: &mut Canvas,
    center: Point,
    radius: f32,
    thickness: f32,
    level: f32,
    charging: bool,
    track: Color,
    fill: Color,
) {
    if radius <= 0.0 || thickness <= 0.0 || !radius.is_finite() || !thickness.is_finite() {
        return;
    }
    canvas.stroke_arc(center, radius, thickness, 0.0, 1.0, track);
    let level = level.clamp(0.0, 1.0);
    if level > 0.0 {
        canvas.stroke_arc(center, radius, thickness, 0.0, level, fill);
    }
    if charging {
        draw_icon(canvas, Icon::Bolt, center, radius * 0.9, fill);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::fnv1a64;

    fn ink_bounds(canvas: &Canvas) -> Option<(u32, u32, u32, u32)> {
        let mut bounds: Option<(u32, u32, u32, u32)> = None;
        for y in 0..canvas.height() {
            for x in 0..canvas.width() {
                if canvas.pixel(x, y)[3] > 0 {
                    let b = bounds.get_or_insert((x, y, x, y));
                    *b = (b.0.min(x), b.1.min(y), b.2.max(x), b.3.max(y));
                }
            }
        }
        bounds
    }

    #[test]
    fn every_icon_stays_in_its_square_and_has_enough_ink() {
        for icon in Icon::ALL {
            let mut canvas = Canvas::new(128, 128);
            draw_icon(
                &mut canvas,
                icon,
                Point::new(64.0, 64.0),
                64.0,
                Color::WHITE,
            );
            let (x0, y0, x1, y1) = ink_bounds(&canvas).expect("icon draws something");
            // Square 32..96 plus half a stroke and one antialiasing pixel.
            let (low, high) = (32 - 4, 96 + 4);
            assert!(
                x0 >= low && y0 >= low && x1 < high && y1 < high,
                "{icon:?} spills: {x0},{y0}..{x1},{y1}"
            );
            let ink: u32 = canvas.pixels().iter().map(|p| u32::from(p[3])).sum::<u32>() / 255;
            assert!(ink > 150, "{icon:?} too faint: {ink} px");
        }
    }

    #[test]
    fn icons_are_all_different() {
        let hashes: Vec<u64> = Icon::ALL
            .iter()
            .map(|&icon| {
                let mut canvas = Canvas::new(64, 64);
                draw_icon(
                    &mut canvas,
                    icon,
                    Point::new(32.0, 32.0),
                    48.0,
                    Color::WHITE,
                );
                fnv1a64(canvas.as_bytes())
            })
            .collect();
        for (i, a) in hashes.iter().enumerate() {
            for (j, b) in hashes.iter().enumerate().skip(i + 1) {
                assert_ne!(a, b, "{:?} == {:?}", Icon::ALL[i], Icon::ALL[j]);
            }
        }
    }

    #[test]
    fn drop_points_up_and_is_symmetric() {
        let mut canvas = Canvas::new(100, 100);
        draw_icon(
            &mut canvas,
            Icon::Drop,
            Point::new(50.0, 50.0),
            80.0,
            Color::WHITE,
        );
        let (x0, y0, x1, y1) = ink_bounds(&canvas).unwrap();
        assert_eq!(x0 + x1, 99, "symmetric about x = 50");
        assert!(y0 <= 13 && y1 >= 83, "{y0}..{y1}");
        // Narrow tip, wide bottom.
        let width = |y: u32| (0..100).filter(|&x| canvas.pixel(x, y)[3] > 128).count();
        assert!(width(20) < width(65) / 3, "{} vs {}", width(20), width(65));
    }

    #[test]
    fn battery_level_and_colors() {
        let theme = Theme::default();
        assert_eq!(battery_color(&theme, 0.82), theme.accent);
        assert_eq!(battery_color(&theme, 0.30), theme.warning);
        assert_eq!(battery_color(&theme, 0.15), theme.warning);
        assert_eq!(battery_color(&theme, 0.1), theme.danger);

        let draw = |level: f32| {
            let mut canvas = Canvas::new(120, 80);
            draw_battery(
                &mut canvas,
                Point::new(60.0, 40.0),
                100.0,
                level,
                false,
                Color::WHITE,
                Color::rgb(0, 255, 0),
            );
            canvas
        };
        let green = |canvas: &Canvas| {
            canvas
                .pixels()
                .iter()
                .filter(|p| p[1] > 200 && p[0] < 50)
                .count()
        };
        let (empty, half, full) = (draw(0.0), draw(0.5), draw(1.0));
        assert_eq!(green(&empty), 0);
        assert!(green(&half) > 0 && green(&full) > green(&half) * 3 / 2);

        let mut ring = Canvas::new(100, 100);
        draw_battery_ring(
            &mut ring,
            Point::new(50.0, 50.0),
            40.0,
            6.0,
            0.25,
            true,
            Color::rgb(60, 60, 60),
            Color::rgb(0, 255, 0),
        );
        // 45° clockwise from 12 o'clock on the ring: (50 + 28.3, 50 − 28.3).
        assert!(ring.pixel(78, 21)[1] > 200, "first quarter filled");
        assert!(ring.pixel(78, 78)[1] < 100, "second quarter is track");
        assert!(ring.pixel(12, 50)[1] < 100, "left side is track");
        assert!(ring.pixel(50, 50)[3] > 0, "bolt in the middle");
    }
}
