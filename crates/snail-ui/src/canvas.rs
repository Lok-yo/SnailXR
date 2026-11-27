//! Premultiplied RGBA8 canvas with analytic antialiased shapes.
//!
//! Shapes use signed distances evaluated at pixel centers; coverage is
//! `clamp(0.5 - distance, 0, 1)`. Only IEEE basic operations and `sqrt` are
//! used (plus the polynomial trigonometry in [`crate::math`]), so output is
//! bit-identical on every platform and golden hashes are stable.

pub mod goo;
pub mod goo_scene;

use crate::color::{blend, Color};
use crate::geom::{Point, Rect};
use crate::math;
use crate::paint::Paint;
use crate::raster::Rasterizer;

/// Pixel buffer the menu is drawn into and uploaded from.
#[derive(Clone, Debug)]
pub struct Canvas {
    width: u32,
    height: u32,
    pixels: Vec<[u8; 4]>,
    clip: Rect,
}

impl Canvas {
    /// Transparent canvas. Dimensions are clamped to at least 1×1.
    pub fn new(width: u32, height: u32) -> Self {
        let width = width.max(1);
        let height = height.max(1);
        Self {
            width,
            height,
            pixels: vec![[0; 4]; width as usize * height as usize],
            clip: Self::full_rect(width, height),
        }
    }

    fn full_rect(width: u32, height: u32) -> Rect {
        Rect::new(0.0, 0.0, width as f32, height as f32)
    }

    pub const fn width(&self) -> u32 {
        self.width
    }

    pub const fn height(&self) -> u32 {
        self.height
    }

    pub fn bounds(&self) -> Rect {
        Self::full_rect(self.width, self.height)
    }

    /// Premultiplied RGBA pixels, row-major, top row first.
    pub fn pixels(&self) -> &[[u8; 4]] {
        &self.pixels
    }

    /// Premultiplied RGBA bytes ready for `vkCmdCopyBufferToImage`.
    pub fn as_bytes(&self) -> &[u8] {
        self.pixels.as_flattened()
    }

    pub fn pixel(&self, x: u32, y: u32) -> [u8; 4] {
        self.pixels[(y * self.width + x) as usize]
    }

    /// Whole pixels of `rect` inside the canvas, as (x0, y0, x1, y1).
    fn pixel_span(&self, rect: Rect) -> (usize, usize, usize, usize) {
        if rect.is_empty() {
            return (0, 0, 0, 0);
        }
        let x0 = rect.x.floor().clamp(0.0, self.width as f32) as usize;
        let y0 = rect.y.floor().clamp(0.0, self.height as f32) as usize;
        let x1 = rect.right().ceil().clamp(0.0, self.width as f32) as usize;
        let y1 = rect.bottom().ceil().clamp(0.0, self.height as f32) as usize;
        (x0, y0, x1.max(x0), y1.max(y0))
    }

    /// Copy of the pixels of `rect` (whole pixels, clamped to the canvas),
    /// row by row; [`Self::write_region`] puts them back.
    pub fn read_region(&self, rect: Rect) -> Vec<[u8; 4]> {
        let (x0, y0, x1, y1) = self.pixel_span(rect);
        let width = self.width as usize;
        let mut out = Vec::with_capacity((x1 - x0) * (y1 - y0));
        for y in y0..y1 {
            out.extend_from_slice(&self.pixels[y * width + x0..y * width + x1]);
        }
        out
    }

    /// Writes pixels read by [`Self::read_region`] with the same `rect`.
    /// Ignores the clip.
    pub fn write_region(&mut self, rect: Rect, pixels: &[[u8; 4]]) {
        let (x0, y0, x1, y1) = self.pixel_span(rect);
        let (width, span) = (self.width as usize, x1 - x0);
        if pixels.len() != span * (y1 - y0) {
            return;
        }
        for (row, y) in (y0..y1).enumerate() {
            self.pixels[y * width + x0..y * width + x1]
                .copy_from_slice(&pixels[row * span..(row + 1) * span]);
        }
    }

    /// Writes `from` mixed toward `to` by `t` (0..1) into `rect`; both come
    /// from [`Self::read_region`] with the same `rect`. Ignores the clip.
    pub fn blend_region(&mut self, rect: Rect, from: &[[u8; 4]], to: &[[u8; 4]], t: f32) {
        let (x0, y0, x1, y1) = self.pixel_span(rect);
        let (width, span) = (self.width as usize, x1 - x0);
        if from.len() != span * (y1 - y0) || to.len() != from.len() {
            return;
        }
        let weight = (t.clamp(0.0, 1.0) * 256.0) as u32;
        for (row, y) in (y0..y1).enumerate() {
            let line = &mut self.pixels[y * width + x0..y * width + x1];
            let range = row * span..(row + 1) * span;
            for ((pixel, a), b) in line.iter_mut().zip(&from[range.clone()]).zip(&to[range]) {
                for channel in 0..4 {
                    let (a, b) = (u32::from(a[channel]), u32::from(b[channel]));
                    pixel[channel] = ((a * (256 - weight) + b * weight + 128) >> 8) as u8;
                }
            }
        }
    }

    /// Writes `pixels` mixed with a uniform premultiplied `color` into `rect`:
    /// when `toward_color` is true, mixes `pixels -> color` by `t` (0..1);
    /// otherwise mixes `color -> pixels` by `t` (0..1). Ignores the clip.
    pub fn blend_region_color(
        &mut self,
        rect: Rect,
        pixels: &[[u8; 4]],
        color: [u8; 4],
        t: f32,
        toward_color: bool,
    ) {
        let (x0, y0, x1, y1) = self.pixel_span(rect);
        let (width, span) = (self.width as usize, x1 - x0);
        if pixels.len() != span * (y1 - y0) {
            return;
        }
        let weight = (t.clamp(0.0, 1.0) * 256.0) as u32;
        let (w_pixels, w_color) = if toward_color {
            (256 - weight, weight)
        } else {
            (weight, 256 - weight)
        };
        let color_weighted = [
            u32::from(color[0]) * w_color + 128,
            u32::from(color[1]) * w_color + 128,
            u32::from(color[2]) * w_color + 128,
            u32::from(color[3]) * w_color + 128,
        ];
        for (row, y) in (y0..y1).enumerate() {
            let line = &mut self.pixels[y * width + x0..y * width + x1];
            let src = &pixels[row * span..(row + 1) * span];
            for (pixel, a) in line.iter_mut().zip(src) {
                for channel in 0..4 {
                    pixel[channel] =
                        ((u32::from(a[channel]) * w_pixels + color_weighted[channel]) >> 8) as u8;
                }
            }
        }
    }

    /// Current clip rectangle.
    pub fn clip(&self) -> Rect {
        self.clip
    }

    /// Restricts drawing to `rect ∩ bounds`; returns the previous clip.
    pub fn set_clip(&mut self, rect: Rect) -> Rect {
        let previous = self.clip;
        self.clip = rect.intersect(self.bounds());
        previous
    }

    pub fn reset_clip(&mut self) {
        self.clip = self.bounds();
    }

    /// Replaces every pixel inside the clip (the whole canvas without
    /// one), so a panel repainted by region clears only that region.
    pub fn clear(&mut self, color: Color) {
        let value = color.premultiplied();
        if self.clip == self.bounds() {
            self.pixels.fill(value);
            return;
        }
        if self.clip.is_empty() {
            return;
        }
        let (x0, y0, x1, y1) = self.pixel_span(self.clip);
        let width = self.width as usize;
        for y in y0..y1 {
            if x0 < x1 {
                self.pixels[y * width + x0..y * width + x1].fill(value);
            }
        }
    }

    /// Integer pixel range `[x0, x1) × [y0, y1)` covering `rect` grown by
    /// one pixel, intersected with the clip.
    fn span(&self, rect: Rect) -> Option<(u32, u32, u32, u32)> {
        let area = rect.inset(-1.0).intersect(self.clip);
        if area.is_empty() {
            return None;
        }
        let x0 = area.x.floor().max(0.0) as u32;
        let y0 = area.y.floor().max(0.0) as u32;
        let x1 = (area.right().ceil() as u32).min(self.width);
        let y1 = (area.bottom().ceil() as u32).min(self.height);
        (x0 < x1 && y0 < y1).then_some((x0, y0, x1, y1))
    }

    /// Partial-pixel clip coverage so clipped edges stay antialiased.
    fn clip_coverage(&self, px: f32, py: f32) -> f32 {
        let c = self.clip;
        let horizontal = (px + 0.5 - c.x).min(c.right() - (px - 0.5)).clamp(0.0, 1.0);
        let vertical = (py + 0.5 - c.y)
            .min(c.bottom() - (py - 0.5))
            .clamp(0.0, 1.0);
        horizontal * vertical
    }

    /// Shades the pixels around `bounds` with a signed distance function.
    fn shade(&mut self, bounds: Rect, color: Color, distance: impl Fn(f32, f32) -> f32) {
        self.shade_with_core(bounds, color, [Rect::default(); 2], distance);
    }

    /// Like [`Self::shade`], but pixels whose centers fall inside one of the
    /// `core` rectangles are known to have full coverage (distance <= -0.5):
    /// they are blended directly without evaluating the distance. The result
    /// is identical; large panels and cards just skip the per-pixel math.
    fn shade_with_core(
        &mut self,
        bounds: Rect,
        color: Color,
        core: [Rect; 2],
        distance: impl Fn(f32, f32) -> f32,
    ) {
        if color.a == 0 {
            return;
        }
        let Some((x0, y0, x1, y1)) = self.span(bounds) else {
            return;
        };
        // Pixels fully inside the clip, where clip coverage is exactly 1.
        let clip_x0 = self.clip.x.ceil().max(0.0) as u32;
        let clip_x1 = (self.clip.right().floor().max(0.0) as u32).min(self.width);
        let clip_y0 = self.clip.y.ceil().max(0.0) as u32;
        let clip_y1 = (self.clip.bottom().floor().max(0.0) as u32).min(self.height);
        let opaque = color.premultiplied();
        for y in y0..y1 {
            let py = y as f32 + 0.5;
            let row = (y * self.width) as usize;
            // Pixel-center x range inside the union of core rects on this row.
            let (mut solid_start, mut solid_end) = (u32::MAX, 0_u32);
            if (clip_y0..clip_y1).contains(&y) {
                for rect in core {
                    if rect.is_empty() || py < rect.y || py >= rect.bottom() {
                        continue;
                    }
                    // Centers x + 0.5 in [rect.x, rect.right()).
                    let start = (rect.x - 0.5).ceil().max(0.0) as u32;
                    let end = ((rect.right() - 0.5).ceil().max(0.0) as u32).min(self.width);
                    solid_start = solid_start.min(start);
                    solid_end = solid_end.max(end);
                }
                solid_start = solid_start.max(clip_x0).max(x0);
                solid_end = solid_end.min(clip_x1).min(x1);
            }
            for x in x0..x1 {
                let index = row + x as usize;
                if x >= solid_start && x < solid_end {
                    if color.a == 255 {
                        self.pixels[index] = opaque;
                    } else {
                        blend(&mut self.pixels[index], color, 255);
                    }
                    continue;
                }
                let px = x as f32 + 0.5;
                let coverage =
                    (0.5 - distance(px, py)).clamp(0.0, 1.0) * self.clip_coverage(px, py);
                if coverage > 0.0 {
                    blend(
                        &mut self.pixels[index],
                        color,
                        (coverage * 255.0 + 0.5) as u8,
                    );
                }
            }
        }
    }

    /// Generic per-pixel shading over the pixels around `bounds`: `sample`
    /// returns the straight color and the shape coverage (`0..=1`) at a
    /// pixel center. Clip coverage is applied on top.
    fn shade_pixels(&mut self, bounds: Rect, mut sample: impl FnMut(f32, f32) -> (Color, f32)) {
        let Some((x0, y0, x1, y1)) = self.span(bounds) else {
            return;
        };
        for y in y0..y1 {
            let py = y as f32 + 0.5;
            let row = (y * self.width) as usize;
            for x in x0..x1 {
                let px = x as f32 + 0.5;
                let (color, coverage) = sample(px, py);
                if color.a == 0 || coverage <= 0.0 {
                    continue;
                }
                let coverage = coverage.min(1.0) * self.clip_coverage(px, py);
                if coverage > 0.0 {
                    blend(
                        &mut self.pixels[row + x as usize],
                        color,
                        (coverage * 255.0 + 0.5) as u8,
                    );
                }
            }
        }
    }

    /// Like [`Self::shade`] with a [`Paint`]; solid paints take the fast path.
    fn shade_paint(&mut self, bounds: Rect, paint: &Paint, distance: impl Fn(f32, f32) -> f32) {
        match paint {
            Paint::Solid(color) => self.shade(bounds, *color, distance),
            Paint::Gradient(gradient) => self.shade_pixels(bounds, |x, y| {
                let coverage = (0.5 - distance(x, y)).clamp(0.0, 1.0);
                if coverage > 0.0 {
                    (gradient.color_at(x, y), coverage)
                } else {
                    (Color::TRANSPARENT, 0.0)
                }
            }),
        }
    }

    /// Rounded rectangle filled with a solid color or a gradient.
    pub fn fill_rounded_rect_paint(&mut self, rect: Rect, radius: f32, paint: impl Into<Paint>) {
        match paint.into() {
            Paint::Solid(color) => self.fill_rounded_rect(rect, radius, color),
            paint => {
                if rect.is_empty() {
                    return;
                }
                let shape = RoundedRect::new(rect, radius);
                self.shade_paint(rect, &paint, |x, y| shape.distance(x, y));
            }
        }
    }

    /// Inner border of `width` pixels, filled with a solid color or a
    /// gradient (an angular gradient gives an iridescent rim).
    pub fn stroke_rounded_rect_paint(
        &mut self,
        rect: Rect,
        radius: f32,
        width: f32,
        paint: impl Into<Paint>,
    ) {
        if rect.is_empty() || width <= 0.0 {
            return;
        }
        let shape = RoundedRect::new(rect, radius);
        let half = width * 0.5;
        self.shade_paint(rect, &paint.into(), |x, y| {
            (shape.distance(x, y) + half).abs() - half
        });
    }

    /// Circle filled with a solid color or a gradient.
    pub fn fill_circle_paint(&mut self, center: Point, radius: f32, paint: impl Into<Paint>) {
        if radius <= 0.0 || !radius.is_finite() {
            return;
        }
        let bounds = Rect::new(
            center.x - radius,
            center.y - radius,
            radius * 2.0,
            radius * 2.0,
        );
        self.shade_paint(bounds, &paint.into(), |x, y| {
            math::length(x - center.x, y - center.y) - radius
        });
    }

    /// Antialiased rectangle (fractional edges blend).
    pub fn fill_rect(&mut self, rect: Rect, color: Color) {
        self.fill_rounded_rect(rect, 0.0, color);
    }

    /// Antialiased rounded rectangle; `radius` is clamped to half the short side.
    pub fn fill_rounded_rect(&mut self, rect: Rect, radius: f32, color: Color) {
        if rect.is_empty() {
            return;
        }
        let shape = RoundedRect::new(rect, radius);
        // Centers at least one pixel from the straight edges and outside the
        // corner squares are at distance <= -1 from the boundary.
        let r = shape.radius + 1.0;
        let core = [
            Rect::new(rect.x + 1.0, rect.y + r, rect.w - 2.0, rect.h - 2.0 * r),
            Rect::new(rect.x + r, rect.y + 1.0, rect.w - 2.0 * r, rect.h - 2.0),
        ];
        self.shade_with_core(rect, color, core, |x, y| shape.distance(x, y));
    }

    /// Border of `width` pixels drawn inside `rect`.
    pub fn stroke_rounded_rect(&mut self, rect: Rect, radius: f32, width: f32, color: Color) {
        if rect.is_empty() || width <= 0.0 {
            return;
        }
        let shape = RoundedRect::new(rect, radius);
        let half = width * 0.5;
        self.shade(rect, color, |x, y| {
            (shape.distance(x, y) + half).abs() - half
        });
    }

    pub fn fill_circle(&mut self, center: Point, radius: f32, color: Color) {
        if radius <= 0.0 || !radius.is_finite() {
            return;
        }
        let bounds = Rect::new(
            center.x - radius,
            center.y - radius,
            radius * 2.0,
            radius * 2.0,
        );
        self.shade(bounds, color, |x, y| {
            math::length(x - center.x, y - center.y) - radius
        });
    }

    /// Ring segment with round caps. Angles are in turns (1.0 = full circle),
    /// measured clockwise from 12 o'clock; `sweep >= 1` draws a full ring.
    pub fn stroke_arc(
        &mut self,
        center: Point,
        radius: f32,
        thickness: f32,
        start: f32,
        sweep: f32,
        color: Color,
    ) {
        if sweep <= 0.0 || thickness <= 0.0 {
            return;
        }
        let half = thickness * 0.5;
        let outer = radius + half;
        let bounds = Rect::new(center.x - outer, center.y - outer, outer * 2.0, outer * 2.0);
        let full = sweep >= 1.0;
        let start = start - start.floor();
        let (start_sin, start_cos) = math::sin_cos_turns(start);
        let (end_sin, end_cos) = math::sin_cos_turns(start + sweep);
        let caps = [
            Point::new(center.x + radius * start_sin, center.y - radius * start_cos),
            Point::new(center.x + radius * end_sin, center.y - radius * end_cos),
        ];
        self.shade(bounds, color, |x, y| {
            let dx = x - center.x;
            let dy = y - center.y;
            let ring = (math::length(dx, dy) - radius).abs() - half;
            if full {
                return ring;
            }
            let mut angle = math::turns_clockwise_from_top(dx, dy) - start;
            if angle < 0.0 {
                angle += 1.0;
            }
            if angle <= sweep {
                ring
            } else {
                caps.iter()
                    .map(|cap| math::length(x - cap.x, y - cap.y) - half)
                    .fold(f32::INFINITY, f32::min)
            }
        });
    }

    /// Antialiased line segment with round caps.
    pub fn line(&mut self, from: Point, to: Point, thickness: f32, color: Color) {
        if thickness <= 0.0 || !thickness.is_finite() {
            return;
        }
        let half = thickness * 0.5;
        let bounds = Rect::new(
            from.x.min(to.x) - half,
            from.y.min(to.y) - half,
            (from.x - to.x).abs() + thickness,
            (from.y - to.y).abs() + thickness,
        );
        let (ex, ey) = (to.x - from.x, to.y - from.y);
        let length_sq = ex * ex + ey * ey;
        self.shade(bounds, color, |x, y| {
            let (px, py) = (x - from.x, y - from.y);
            let t = if length_sq > 0.0 {
                ((px * ex + py * ey) / length_sq).clamp(0.0, 1.0)
            } else {
                0.0
            };
            math::length(px - ex * t, py - ey * t) - half
        });
    }

    /// Antialiased filled polygon (nonzero winding) with exact area
    /// coverage, rasterized like glyph outlines. Polygons larger than
    /// 4096 px per side are ignored (bounded memory).
    pub fn fill_polygon(&mut self, points: &[Point], color: Color) {
        if points.len() < 3 || color.a == 0 {
            return;
        }
        let (mut min_x, mut min_y) = (f32::INFINITY, f32::INFINITY);
        let (mut max_x, mut max_y) = (f32::NEG_INFINITY, f32::NEG_INFINITY);
        for point in points {
            if !point.x.is_finite() || !point.y.is_finite() {
                return;
            }
            min_x = min_x.min(point.x);
            min_y = min_y.min(point.y);
            max_x = max_x.max(point.x);
            max_y = max_y.max(point.y);
        }
        let bounds = Rect::new(min_x, min_y, max_x - min_x, max_y - min_y);
        if bounds.inset(-1.0).intersect(self.clip).is_empty() {
            return;
        }
        // One pixel of padding keeps every point inside the mask.
        let left64 = f64::from(min_x).floor() as i64 - 1;
        let top64 = f64::from(min_y).floor() as i64 - 1;
        let right64 = f64::from(max_x).ceil() as i64 + 1;
        let bottom64 = f64::from(max_y).ceil() as i64 + 1;
        let width64 = (right64 - left64).max(1);
        let height64 = (bottom64 - top64).max(1);
        if width64 > 4096 || height64 > 4096 {
            return;
        }
        let (Ok(left), Ok(top)) = (i32::try_from(left64), i32::try_from(top64)) else {
            return;
        };
        let (width, height) = (width64 as usize, height64 as usize);
        let local = |p: Point| [p.x - left as f32, p.y - top as f32];
        let mut rasterizer = Rasterizer::new(width, height);
        for (index, point) in points.iter().enumerate() {
            let next = points[(index + 1) % points.len()];
            rasterizer.line(local(*point), local(next));
        }
        let coverage = rasterizer.coverage();
        self.blend_mask(left, top, width as u32, height as u32, &coverage, color);
    }

    /// Blends an 8-bit coverage mask (e.g. a glyph) at integer position.
    pub fn blend_mask(
        &mut self,
        x: i32,
        y: i32,
        width: u32,
        height: u32,
        coverage: &[u8],
        color: Color,
    ) {
        debug_assert_eq!(coverage.len(), (width * height) as usize);
        let clip_x0 = self.clip.x.ceil() as i32;
        let clip_y0 = self.clip.y.ceil() as i32;
        let clip_x1 = self.clip.right().floor() as i32;
        let clip_y1 = self.clip.bottom().floor() as i32;
        for row in 0..height as i32 {
            let ty = y + row;
            if ty < clip_y0 || ty >= clip_y1 {
                continue;
            }
            for column in 0..width as i32 {
                let tx = x + column;
                if tx < clip_x0 || tx >= clip_x1 {
                    continue;
                }
                let value = coverage[(row * width as i32 + column) as usize];
                if value != 0 {
                    let index = (ty as u32 * self.width + tx as u32) as usize;
                    blend(&mut self.pixels[index], color, value);
                }
            }
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) struct RoundedRect {
    cx: f32,
    cy: f32,
    hx: f32,
    hy: f32,
    radius: f32,
}

impl RoundedRect {
    pub(crate) fn new(rect: Rect, radius: f32) -> Self {
        let hx = (rect.w * 0.5).max(0.0);
        let hy = (rect.h * 0.5).max(0.0);
        let max_radius = hx.min(hy).max(0.0);
        let radius = if radius.is_finite() {
            radius.clamp(0.0, max_radius)
        } else {
            0.0
        };
        Self {
            cx: rect.x + rect.w * 0.5,
            cy: rect.y + rect.h * 0.5,
            hx,
            hy,
            radius,
        }
    }

    pub(crate) fn distance(&self, x: f32, y: f32) -> f32 {
        let qx = (x - self.cx).abs() - (self.hx - self.radius);
        let qy = (y - self.cy).abs() - (self.hy - self.radius);
        math::length(qx.max(0.0), qy.max(0.0)) + qx.max(qy).min(0.0) - self.radius
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn alpha(canvas: &Canvas, x: u32, y: u32) -> u8 {
        canvas.pixel(x, y)[3]
    }

    #[test]
    fn integer_rect_is_crisp_and_fractional_edges_blend() {
        let mut canvas = Canvas::new(10, 10);
        canvas.fill_rect(Rect::new(2.0, 2.0, 4.0, 4.0), Color::WHITE);
        assert_eq!(alpha(&canvas, 2, 2), 255);
        assert_eq!(alpha(&canvas, 5, 5), 255);
        assert_eq!(alpha(&canvas, 1, 2), 0);
        assert_eq!(alpha(&canvas, 6, 2), 0);
        let mut canvas = Canvas::new(10, 10);
        canvas.fill_rect(Rect::new(2.5, 2.0, 4.0, 4.0), Color::WHITE);
        assert_eq!(alpha(&canvas, 2, 3), 128);
        assert_eq!(alpha(&canvas, 6, 3), 128);
    }

    #[test]
    fn solid_core_fast_path_matches_the_distance_function() {
        for (rect, radius) in [
            (Rect::new(3.3, 4.7, 50.2, 31.9), 9.0),
            (Rect::new(0.0, 0.0, 64.0, 48.0), 0.0),
            (Rect::new(10.5, 2.25, 20.0, 40.0), 25.0),
        ] {
            for clip in [
                Rect::new(0.0, 0.0, 64.0, 48.0),
                Rect::new(7.5, 9.25, 30.0, 20.5),
            ] {
                let color = Color::rgba(200, 120, 40, 230);
                let mut fast = Canvas::new(64, 48);
                fast.set_clip(clip);
                fast.fill_rounded_rect(rect, radius, color);
                let mut reference = Canvas::new(64, 48);
                reference.set_clip(clip);
                let shape = RoundedRect::new(rect, radius);
                reference.shade(rect, color, |x, y| shape.distance(x, y));
                assert_eq!(
                    fast.pixels(),
                    reference.pixels(),
                    "{rect:?} r={radius} {clip:?}"
                );
            }
        }
    }

    #[test]
    fn clip_limits_drawing() {
        let mut canvas = Canvas::new(10, 10);
        canvas.set_clip(Rect::new(0.0, 0.0, 5.0, 10.0));
        canvas.fill_rect(canvas.bounds(), Color::WHITE);
        assert_eq!(alpha(&canvas, 4, 4), 255);
        assert_eq!(alpha(&canvas, 5, 4), 0);
        canvas.reset_clip();
        canvas.blend_mask(8, 8, 3, 3, &[255; 9], Color::WHITE);
        assert_eq!(alpha(&canvas, 9, 9), 255);
    }

    #[test]
    fn circle_and_arc_cover_expected_pixels() {
        let mut canvas = Canvas::new(40, 40);
        canvas.fill_circle(Point::new(20.0, 20.0), 10.0, Color::WHITE);
        assert_eq!(alpha(&canvas, 20, 20), 255);
        assert_eq!(alpha(&canvas, 20, 5), 0);
        let mut canvas = Canvas::new(40, 40);
        // Quarter ring from 12 to 3 o'clock.
        canvas.stroke_arc(Point::new(20.0, 20.0), 12.0, 4.0, 0.0, 0.25, Color::WHITE);
        assert!(alpha(&canvas, 28, 11) > 200, "upper-right quadrant drawn");
        assert_eq!(alpha(&canvas, 11, 28), 0, "lower-left quadrant empty");
        assert_eq!(alpha(&canvas, 20, 20), 0, "hole stays empty");
    }

    #[test]
    fn solid_paint_matches_the_solid_fill_and_gradient_varies() {
        let rect = Rect::new(3.5, 4.0, 40.0, 30.0);
        let color = Color::rgba(10, 200, 90, 220);
        let mut solid = Canvas::new(48, 40);
        solid.fill_rounded_rect(rect, 8.0, color);
        let mut painted = Canvas::new(48, 40);
        painted.fill_rounded_rect_paint(rect, 8.0, color);
        assert_eq!(solid.pixels(), painted.pixels());

        let gradient = crate::paint::Gradient::linear(
            Point::new(rect.x, 0.0),
            Point::new(rect.right(), 0.0),
            &[Color::rgb(255, 0, 0), Color::rgb(0, 0, 255)],
        );
        let mut canvas = Canvas::new(48, 40);
        canvas.fill_rounded_rect_paint(rect, 8.0, gradient);
        let left = canvas.pixel(6, 20);
        let right = canvas.pixel(41, 20);
        assert_eq!(left[3], 255);
        assert!(left[0] > 220 && left[2] < 35, "{left:?}");
        assert!(right[2] > 220 && right[0] < 35, "{right:?}");
        assert_eq!(canvas.pixel(1, 1), [0; 4], "outside stays empty");
        // Same coverage as the solid fill: only the colors change.
        let alphas = |c: &Canvas| c.pixels().iter().map(|p| p[3]).collect::<Vec<_>>();
        let mut opaque = Canvas::new(48, 40);
        opaque.fill_rounded_rect(rect, 8.0, Color::WHITE);
        assert_eq!(alphas(&canvas), alphas(&opaque));
    }

    #[test]
    fn polygon_coverage_is_exact_and_winding_free() {
        let square = [
            Point::new(2.0, 2.0),
            Point::new(6.0, 2.0),
            Point::new(6.0, 6.0),
            Point::new(2.0, 6.0),
        ];
        let mut a = Canvas::new(10, 10);
        a.fill_polygon(&square, Color::WHITE);
        let mut b = Canvas::new(10, 10);
        b.fill_rect(Rect::new(2.0, 2.0, 4.0, 4.0), Color::WHITE);
        assert_eq!(a.pixels(), b.pixels());
        let mut reversed = square;
        reversed.reverse();
        let mut c = Canvas::new(10, 10);
        c.fill_polygon(&reversed, Color::WHITE);
        assert_eq!(a.pixels(), c.pixels());
        // Triangle of area 0.5 · 20 · 16 = 160 px², partly off-canvas.
        let mut t = Canvas::new(24, 24);
        t.fill_polygon(
            &[
                Point::new(2.3, 3.1),
                Point::new(22.3, 3.1),
                Point::new(8.0, 19.1),
            ],
            Color::WHITE,
        );
        let area: f32 = t.pixels().iter().map(|p| f32::from(p[3]) / 255.0).sum();
        assert!((area - 160.0).abs() < 1.0, "{area}");
        let mut clipped = Canvas::new(8, 8);
        clipped.fill_polygon(
            &[
                Point::new(-20.0, -20.0),
                Point::new(30.0, -20.0),
                Point::new(4.0, 30.0),
            ],
            Color::WHITE,
        );
        assert_eq!(clipped.pixel(4, 4)[3], 255);
        let mut degenerate = Canvas::new(8, 8);
        degenerate.fill_polygon(&[Point::new(1.0, 1.0), Point::new(5.0, 5.0)], Color::WHITE);
        assert!(degenerate.pixels().iter().all(|p| p[3] == 0));
    }

    #[test]
    fn line_has_round_caps() {
        let mut canvas = Canvas::new(20, 10);
        canvas.line(
            Point::new(5.0, 5.0),
            Point::new(15.0, 5.0),
            2.0,
            Color::WHITE,
        );
        assert_eq!(alpha(&canvas, 10, 4), 255);
        assert_eq!(alpha(&canvas, 10, 7), 0);
        assert_eq!(alpha(&canvas, 17, 4), 0);
    }
}
