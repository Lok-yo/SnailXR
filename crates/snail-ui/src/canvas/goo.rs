//! Liquid «goo» field: signed-distance primitives joined with a polynomial
//! smooth-min, so nearby drops fuse like metaballs.
//!
//! This is the CPU reference of the «Gota» layer (plan
//! `BUBBLE_MENU_ROCIO_PLAN.md`, BUB-1). The Vulkan compute shader of BUB-5
//! mirrors these formulas one to one; golden images and PC previews come from
//! here. Like the rest of the canvas, only IEEE basic operations, `sqrt` and
//! the polynomial trigonometry of [`crate::math`] are used.

use super::Canvas;
use crate::color::{mul255, Color};
use crate::geom::{Point, Rect};
use crate::math;
use crate::paint::{Gradient, GradientKind};

/// Primitive budget of one field; the GPU uniform buffer has the same size.
pub const MAX_GOO_SHAPES: usize = 16;

/// One primitive of the field, in canvas pixels.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum GooShape {
    Circle {
        center: Point,
        radius: f32,
    },
    /// Ellipse with semi-axis `along` on the unit vector `axis` and
    /// `across` perpendicular to it.
    Ellipse {
        center: Point,
        along: f32,
        across: f32,
        axis: Point,
    },
    RoundedRect {
        rect: Rect,
        radius: f32,
    },
}

impl GooShape {
    pub const fn circle(center: Point, radius: f32) -> Self {
        Self::Circle { center, radius }
    }

    pub const fn rounded_rect(rect: Rect, radius: f32) -> Self {
        Self::RoundedRect { rect, radius }
    }

    /// A drop of `radius` stretched by `stretch` along `axis` and squeezed
    /// by the same factor across it, so its area is preserved (squash &
    /// stretch). `stretch == 1` is a circle; `stretch < 1` flattens it.
    pub fn drop(center: Point, radius: f32, stretch: f32, axis: Point) -> Self {
        if !stretch.is_finite() || !radius.is_finite() || radius <= 0.0 {
            return Self::circle(center, radius.max(0.0));
        }
        let stretch = stretch.clamp(0.25, 4.0);
        let length = math::length(axis.x, axis.y);
        if (stretch - 1.0).abs() < 1e-4 || !length.is_finite() || length < 1e-6 {
            return Self::circle(center, radius);
        }
        Self::Ellipse {
            center,
            along: radius * stretch,
            across: radius / stretch,
            axis: Point::new(axis.x / length, axis.y / length),
        }
    }

    /// Signed distance (negative inside). Exact for circles and rounded
    /// rectangles; the ellipse uses the first-order approximation
    /// `k0·(k0 − 1)/k1`, exact on the axes and close elsewhere.
    pub fn distance(&self, x: f32, y: f32) -> f32 {
        match *self {
            Self::Circle { center, radius } => math::length(x - center.x, y - center.y) - radius,
            Self::Ellipse {
                center,
                along,
                across,
                axis,
            } => {
                if along <= 1e-6 || across <= 1e-6 {
                    return math::length(x - center.x, y - center.y);
                }
                let (dx, dy) = (x - center.x, y - center.y);
                let local_x = dx * axis.x + dy * axis.y;
                let local_y = dy * axis.x - dx * axis.y;
                let k0 = math::length(local_x / along, local_y / across);
                let k1 = math::length(local_x / (along * along), local_y / (across * across));
                if k1 < 1e-9 {
                    -along.min(across)
                } else {
                    k0 * (k0 - 1.0) / k1
                }
            }
            Self::RoundedRect { rect, radius } => {
                super::RoundedRect::new(rect, radius).distance(x, y)
            }
        }
    }

    /// Axis-aligned box containing the shape.
    pub fn bounds(&self) -> Rect {
        match *self {
            Self::Circle { center, radius } => Rect::new(
                center.x - radius,
                center.y - radius,
                radius * 2.0,
                radius * 2.0,
            ),
            Self::Ellipse {
                center,
                along,
                across,
                axis,
            } => {
                // Extent of a rotated ellipse on each screen axis.
                let half_w = math::length(along * axis.x, across * axis.y);
                let half_h = math::length(along * axis.y, across * axis.x);
                Rect::new(
                    center.x - half_w,
                    center.y - half_h,
                    half_w * 2.0,
                    half_h * 2.0,
                )
            }
            Self::RoundedRect { rect, .. } => rect,
        }
    }
}

/// Polynomial smooth minimum: equals `min(a, b)` when the two distances
/// differ by more than `k`, and bulges by at most `k / 4` where they meet.
pub fn smooth_min(a: f32, b: f32, k: f32) -> f32 {
    if k <= 0.0 {
        return a.min(b);
    }
    let h = (k - (a - b).abs()).max(0.0) / k;
    a.min(b) - h * h * k * 0.25
}

/// Up to [`MAX_GOO_SHAPES`] primitives fused with [`smooth_min`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GooField {
    shapes: [GooShape; MAX_GOO_SHAPES],
    count: usize,
    /// Fusion distance `k` in pixels: shapes closer than this melt together.
    pub smoothness: f32,
}

impl GooField {
    pub const fn new(smoothness: f32) -> Self {
        Self {
            shapes: [GooShape::Circle {
                center: Point::new(0.0, 0.0),
                radius: 0.0,
            }; MAX_GOO_SHAPES],
            count: 0,
            smoothness,
        }
    }

    /// Adds a primitive; returns `false` (and drops it) when full.
    pub fn push(&mut self, shape: GooShape) -> bool {
        if self.count == MAX_GOO_SHAPES {
            return false;
        }
        self.shapes[self.count] = shape;
        self.count += 1;
        true
    }

    pub fn shapes(&self) -> &[GooShape] {
        &self.shapes[..self.count]
    }

    pub fn clear(&mut self) {
        self.count = 0;
    }

    /// Signed distance of the fused field. Shapes are folded in order, so
    /// the GPU mirror must keep the same order to match bit for bit.
    pub fn distance(&self, x: f32, y: f32) -> f32 {
        let mut shapes = self.shapes().iter();
        let Some(first) = shapes.next() else {
            return f32::INFINITY;
        };
        shapes.fold(first.distance(x, y), |field, shape| {
            smooth_min(field, shape.distance(x, y), self.smoothness)
        })
    }

    /// Outward unit normal from central differences one pixel apart.
    /// `(0, 0)` on a flat spot.
    pub fn normal(&self, x: f32, y: f32) -> Point {
        let gx = self.distance(x + 1.0, y) - self.distance(x - 1.0, y);
        let gy = self.distance(x, y + 1.0) - self.distance(x, y - 1.0);
        let length = math::length(gx, gy);
        if length < 1e-6 {
            Point::default()
        } else {
            Point::new(gx / length, gy / length)
        }
    }

    /// Box containing every pixel the field can cover: the union of the
    /// shapes grown by the most smooth-min can bulge (`k / 4`).
    pub fn bounds(&self) -> Rect {
        let mut shapes = self.shapes().iter();
        let Some(first) = shapes.next() else {
            return Rect::default();
        };
        let union = shapes.fold(first.bounds(), |acc, shape| {
            let b = shape.bounds();
            let x = acc.x.min(b.x);
            let y = acc.y.min(b.y);
            Rect::new(
                x,
                y,
                acc.right().max(b.right()) - x,
                acc.bottom().max(b.bottom()) - y,
            )
        });
        union.inset(-(self.smoothness.max(0.0) * 0.25 + 1.0))
    }
    /// Extra padding beyond the two-shape `k / 4` bulge needed when folding
    /// 3 or more shapes sequentially with `smooth_min`.
    pub(crate) fn extra_bulge_pad(&self) -> f32 {
        extra_bulge_pad(self.count, self.smoothness)
    }

    /// Box containing every pixel the field can cover, accounting for
    /// accumulated smooth-min bulge across all shapes in the field.
    pub fn cull_bounds(&self) -> Rect {
        let bounds = self.bounds();
        if bounds.is_empty() {
            return bounds;
        }
        bounds.inset(-self.extra_bulge_pad())
    }
}

/// Extra smooth-min bulge beyond `k / 4` when folding `count` shapes
/// sequentially (`b_1 = 0`, `b_i = b_{i-1} + (1 - b_{i-1})^2 / 4`).
pub(crate) fn extra_bulge_pad(count: usize, smoothness: f32) -> f32 {
    if count <= 2 || smoothness <= 0.0 {
        return 0.0;
    }
    let mut factor = 0.0_f32;
    for _ in 1..count.min(MAX_GOO_SHAPES) {
        let rem = 1.0 - factor;
        factor += rem * rem * 0.25;
    }
    (factor - 0.25).max(0.0) * smoothness
}

/// How the liquid is shaded. Each appearance has one
/// ([`crate::Appearance::liquid`]).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LiquidStyle {
    /// Body gradient from the top-left to the bottom-right corner of the
    /// field bounds. Alpha is the opacity at the edge.
    pub body: [Color; 3],
    /// Fraction of the body opacity kept deep inside the liquid; the edge
    /// is denser, like a soap film seen at a grazing angle.
    pub core_opacity: f32,
    /// Iridescent rim colors, cycled around the outward normal.
    pub rim: [Color; 3],
    /// Rim width in pixels, measured inward from the edge.
    pub rim_width: f32,
    /// Rim opacity at the edge, `0..=1`.
    pub rim_strength: f32,
    /// Specular highlight color.
    pub glare: Color,
    /// Highlight opacity at its peak, `0..=1`.
    pub glare_strength: f32,
    /// Direction towards the light (y down); normalized when used.
    pub light: Point,
}

impl LiquidStyle {
    /// Width of the band inside the edge where the normal matters.
    pub(crate) fn edge_band(&self) -> f32 {
        self.rim_width.max(0.5) * 2.5
    }
}

/// A change of [`LiquidStyle`] sweeping over the field: inside a circle
/// that grows from `center` the liquid takes the `next` style, outside it
/// keeps the scene's style, with a soft front of `softness` pixels (plan
/// §4: the appearance «wave»).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GooWave {
    pub next: LiquidStyle,
    /// Where the wave starts, in canvas pixels.
    pub center: Point,
    /// Front radius in pixels; grows from `0` until it covers the field.
    pub radius: f32,
    /// Width of the soft front in pixels (at least one).
    pub softness: f32,
}

impl GooWave {
    /// Softness actually used (finite, at least one pixel).
    pub(crate) fn sanitized_softness(&self) -> f32 {
        if self.softness.is_finite() {
            self.softness.max(1.0)
        } else {
            1.0
        }
    }

    /// Share of `next` at `(x, y)`, as the byte both sides blend with.
    pub(crate) fn weight(&self, x: f32, y: f32) -> u8 {
        let distance = math::length(x - self.center.x, y - self.center.y);
        let weight = (self.radius - distance) / self.sanitized_softness() + 0.5;
        (weight.clamp(0.0, 1.0) * 255.0 + 0.5) as u8
    }
}

/// A [`LiquidStyle`] ready to shade pixels of one field.
struct Shading<'a> {
    style: &'a LiquidStyle,
    body: Gradient,
    rim: Gradient,
    light: Point,
    rim_width: f32,
    band: f32,
}

impl<'a> Shading<'a> {
    fn new(style: &'a LiquidStyle, bounds: Rect) -> Self {
        Self {
            style,
            body: Gradient::linear(
                Point::new(bounds.x, bounds.y),
                Point::new(bounds.right(), bounds.bottom()),
                &style.body,
            ),
            rim: Gradient::even(
                GradientKind::Angular {
                    center: Point::default(),
                    start: 0.0,
                },
                &[style.rim[0], style.rim[1], style.rim[2], style.rim[0]],
            ),
            light: super::goo_scene::normalized_light(style.light),
            rim_width: style.rim_width.max(0.5),
            band: style.edge_band(),
        }
    }

    /// Unpremultiplied color of the liquid at `(x, y)`, `distance` inside
    /// the edge; `normal` is computed once and shared between styles.
    fn color(&self, x: f32, y: f32, distance: f32, normal: &mut impl FnMut() -> Point) -> Color {
        let style = self.style;
        let base = self.body.color_at(x, y);
        let mut rgb = [
            f32::from(base.r) / 255.0,
            f32::from(base.g) / 255.0,
            f32::from(base.b) / 255.0,
        ];
        // 1 on the edge, 0 deeper than the band.
        let edge = (1.0 + distance / self.band).clamp(0.0, 1.0);
        let core = style.core_opacity.clamp(0.0, 1.0);
        let mut alpha = f32::from(base.a) / 255.0 * (core + (1.0 - core) * edge * edge);
        if edge > 0.0 {
            let normal = normal();
            let mut over = |color: Color, weight: f32| {
                let weight = weight.clamp(0.0, 1.0) * f32::from(color.a) / 255.0;
                if weight <= 0.0 {
                    return;
                }
                let target = [color.r, color.g, color.b];
                for (channel, value) in rgb.iter_mut().zip(target) {
                    *channel += (f32::from(value) / 255.0 - *channel) * weight;
                }
                alpha += (1.0 - alpha) * weight;
            };
            // Iridescent rim, strongest on the edge.
            let rim_weight = (1.0 + distance / self.rim_width).clamp(0.0, 1.0);
            if rim_weight > 0.0 && (normal.x != 0.0 || normal.y != 0.0) {
                let turns = math::turns_clockwise_from_top(normal.x, normal.y);
                over(
                    self.rim.sample(turns),
                    rim_weight * rim_weight * style.rim_strength,
                );
            }
            // Specular crescent just inside the edge that faces the light,
            // and a faint bounce of the middle rim color opposite to it.
            let facing = normal.x * self.light.x + normal.y * self.light.y;
            let peak = self.rim_width * 1.2;
            let crescent = (1.0 - (distance + peak).abs() / peak).clamp(0.0, 1.0);
            if facing > 0.0 {
                let f2 = facing * facing;
                over(style.glare, f2 * f2 * f2 * crescent * style.glare_strength);
            } else if facing < 0.0 {
                let f2 = facing * facing;
                over(
                    style.rim[1],
                    f2 * f2 * crescent * crescent * style.glare_strength * 0.35,
                );
            }
        }
        let byte = |value: f32| (value.clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
        Color::rgba(byte(rgb[0]), byte(rgb[1]), byte(rgb[2]), byte(alpha))
    }
}

/// `a` and `b` mixed by `weight` (share of `b`), channel by channel, with
/// the integer math of the shader.
fn mix_bytes(a: Color, b: Color, weight: u8) -> Color {
    let keep = 255 - weight;
    let channel = |a: u8, b: u8| mul255(a, keep).saturating_add(mul255(b, weight));
    Color::rgba(
        channel(a.r, b.r),
        channel(a.g, b.g),
        channel(a.b, b.b),
        channel(a.a, b.a),
    )
}

impl Canvas {
    /// Paints a liquid field: body gradient, denser edge, iridescent rim by
    /// normal angle, a specular crescent facing the light and a faint
    /// colored bounce on the opposite side. Antialiased by distance.
    pub fn goo(&mut self, field: &GooField, style: &LiquidStyle) {
        self.goo_wave(field, style, None);
    }

    /// [`Self::goo`] with the style changing under a [`GooWave`].
    pub fn goo_wave(&mut self, field: &GooField, style: &LiquidStyle, wave: Option<&GooWave>) {
        let bounds = field.bounds();
        if bounds.is_empty() {
            return;
        }
        let current = Shading::new(style, bounds);
        let next = wave.map(|wave| (wave, Shading::new(&wave.next, bounds)));
        let cull = field.cull_bounds();
        self.shade_pixels(cull, |x, y| {
            let distance = field.distance(x, y);
            let coverage = (0.5 - distance).clamp(0.0, 1.0);
            if coverage <= 0.0 {
                return (Color::TRANSPARENT, 0.0);
            }
            let mut cached = None;
            let mut normal = || *cached.get_or_insert_with(|| field.normal(x, y));
            let weight = next.as_ref().map_or(0, |(wave, _)| wave.weight(x, y));
            let color = match &next {
                Some((_, next)) if weight == 255 => next.color(x, y, distance, &mut normal),
                Some((_, next)) if weight > 0 => {
                    let old = current.color(x, y, distance, &mut normal);
                    let new = next.color(x, y, distance, &mut normal);
                    mix_bytes(old, new, weight)
                }
                _ => current.color(x, y, distance, &mut normal),
            };
            (color, coverage)
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn style() -> LiquidStyle {
        LiquidStyle {
            body: [Color::rgb(40, 70, 90); 3],
            core_opacity: 1.0,
            rim: [Color::WHITE; 3],
            rim_width: 4.0,
            rim_strength: 0.0,
            glare: Color::WHITE,
            glare_strength: 0.0,
            light: Point::new(-1.0, -1.0),
        }
    }

    #[test]
    fn smooth_min_matches_min_far_apart_and_bulges_by_a_quarter_k() {
        assert_eq!(smooth_min(1.0, 9.0, 4.0), 1.0);
        assert_eq!(smooth_min(5.0, 5.0, 8.0), 3.0);
        assert_eq!(smooth_min(2.0, 3.0, 0.0), 2.0);
        assert!(smooth_min(2.0, 3.0, 4.0) < 2.0);
    }

    #[test]
    fn ellipse_distance_is_exact_on_the_axes_and_drop_preserves_area() {
        let drop = GooShape::drop(Point::new(0.0, 0.0), 10.0, 2.0, Point::new(0.0, 3.0));
        let GooShape::Ellipse { along, across, .. } = drop else {
            panic!("stretched drop is an ellipse");
        };
        assert_eq!((along, across), (20.0, 5.0));
        assert!((along * across - 100.0).abs() < 1e-4, "area preserved");
        // The axis points down: 20 px along y, 5 px along x.
        assert!(drop.distance(0.0, 20.0).abs() < 1e-4);
        assert!(drop.distance(5.0, 0.0).abs() < 1e-4);
        assert!((drop.distance(0.0, 30.0) - 10.0).abs() < 1e-4);
        assert!(drop.distance(0.0, 0.0) < 0.0);
        let b = drop.bounds();
        assert!(
            (b.w - 10.0).abs() < 1e-4 && (b.h - 40.0).abs() < 1e-4,
            "{b:?}"
        );
        assert_eq!(
            GooShape::drop(Point::new(1.0, 2.0), 7.0, 1.0, Point::new(1.0, 0.0)),
            GooShape::circle(Point::new(1.0, 2.0), 7.0)
        );
    }

    #[test]
    fn nearby_drops_fuse_and_distant_ones_do_not() {
        let mut field = GooField::new(24.0);
        assert!(field.push(GooShape::circle(Point::new(20.0, 20.0), 10.0)));
        assert!(field.push(GooShape::circle(Point::new(44.0, 20.0), 10.0)));
        // Midpoint of the 4 px gap: outside each circle, inside the fusion.
        assert!(field.distance(32.0, 20.0) < 0.0, "neck forms");
        let mut far = GooField::new(24.0);
        far.push(GooShape::circle(Point::new(20.0, 20.0), 10.0));
        far.push(GooShape::circle(Point::new(90.0, 20.0), 10.0));
        assert!(far.distance(55.0, 20.0) > 0.0, "no bridge");
    }

    #[test]
    fn field_is_capped_and_normals_point_outward() {
        let mut field = GooField::new(0.0);
        for i in 0..MAX_GOO_SHAPES {
            assert!(field.push(GooShape::circle(Point::new(i as f32 * 50.0, 0.0), 5.0)));
        }
        assert!(!field.push(GooShape::circle(Point::new(0.0, 0.0), 1.0)));
        assert_eq!(field.shapes().len(), MAX_GOO_SHAPES);
        let mut one = GooField::new(0.0);
        one.push(GooShape::circle(Point::new(0.0, 0.0), 10.0));
        let n = one.normal(10.0, 0.0);
        assert!(n.x > 0.999 && n.y.abs() < 1e-3, "{n:?}");
        let n = one.normal(0.0, -10.0);
        assert!(n.y < -0.999, "{n:?}");
        assert_eq!(GooField::new(4.0).distance(0.0, 0.0), f32::INFINITY);
        assert!(GooField::new(4.0).bounds().is_empty());
    }

    #[test]
    fn goo_fill_covers_the_field_and_bridges_the_gap() {
        let mut field = GooField::new(24.0);
        field.push(GooShape::circle(Point::new(20.0, 20.0), 10.0));
        field.push(GooShape::circle(Point::new(44.0, 20.0), 10.0));
        let mut canvas = Canvas::new(64, 40);
        canvas.goo(&field, &style());
        assert_eq!(canvas.pixel(20, 20)[3], 255);
        assert_eq!(canvas.pixel(31, 19)[3], 255, "bridge is solid");
        assert_eq!(canvas.pixel(2, 2), [0; 4]);
        assert_eq!(canvas.pixel(31, 4), [0; 4], "above the neck stays empty");
    }

    #[test]
    fn rim_and_glare_change_only_the_edge_band() {
        let mut field = GooField::new(0.0);
        field.push(GooShape::circle(Point::new(50.0, 50.0), 40.0));
        let mut plain = Canvas::new(100, 100);
        plain.goo(&field, &style());
        let mut shiny = Canvas::new(100, 100);
        shiny.goo(
            &field,
            &LiquidStyle {
                rim_strength: 0.8,
                glare_strength: 1.0,
                ..style()
            },
        );
        // Deep inside: identical. Top-left edge (facing the light): brighter.
        assert_eq!(plain.pixel(50, 50), shiny.pixel(50, 50));
        let (a, b) = (plain.pixel(25, 25), shiny.pixel(25, 25));
        assert!(b[0] > a[0] + 60, "{a:?} → {b:?}");
    }

    #[test]
    fn core_opacity_thins_the_center_only() {
        let mut field = GooField::new(0.0);
        field.push(GooShape::circle(Point::new(50.0, 50.0), 40.0));
        let mut canvas = Canvas::new(100, 100);
        canvas.goo(
            &field,
            &LiquidStyle {
                core_opacity: 0.5,
                ..style()
            },
        );
        assert_eq!(canvas.pixel(50, 50)[3], 128);
        assert!(canvas.pixel(50, 11)[3] > 200, "edge stays dense");
    }
}
