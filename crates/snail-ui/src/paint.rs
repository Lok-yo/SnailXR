//! Gradients: linear, radial and angular (conic), with up to
//! [`Gradient::MAX_STOPS`] color stops interpolated in straight sRGB.
//!
//! Only IEEE basic operations, `sqrt` and the polynomial `atan2` of
//! [`crate::math`] are used, so gradients are bit-identical on every host.

use crate::color::Color;
use crate::geom::Point;
use crate::math;

/// One color stop. `offset` is in `[0, 1]`.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct GradientStop {
    pub offset: f32,
    pub color: Color,
}

impl GradientStop {
    pub const fn new(offset: f32, color: Color) -> Self {
        Self { offset, color }
    }
}

/// How a pixel position maps to the gradient parameter `t`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum GradientKind {
    /// `t` is the projection on the segment `from → to`.
    Linear { from: Point, to: Point },
    /// `t` is the distance to `center` divided by `radius`.
    Radial { center: Point, radius: f32 },
    /// `t` is the angle around `center` in turns, clockwise from 12
    /// o'clock, starting at `start` turns. Wraps, so the last stop should
    /// usually repeat the first one.
    Angular { center: Point, start: f32 },
}

/// A gradient with 2 to [`Gradient::MAX_STOPS`] stops.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Gradient {
    pub kind: GradientKind,
    stops: [GradientStop; Gradient::MAX_STOPS],
    count: usize,
}

impl Gradient {
    pub const MAX_STOPS: usize = 6;

    /// `stops` must be sorted by offset; extra stops beyond
    /// [`Self::MAX_STOPS`] are ignored. An empty list paints transparent.
    pub fn new(kind: GradientKind, stops: &[GradientStop]) -> Self {
        let mut array = [GradientStop::default(); Self::MAX_STOPS];
        let count = stops.len().min(Self::MAX_STOPS);
        array[..count].copy_from_slice(&stops[..count]);
        Self {
            kind,
            stops: array,
            count,
        }
    }

    /// Stops evenly spaced from 0 to 1.
    pub fn even(kind: GradientKind, colors: &[Color]) -> Self {
        let count = colors.len().min(Self::MAX_STOPS);
        let mut stops = [GradientStop::default(); Self::MAX_STOPS];
        for (index, color) in colors[..count].iter().enumerate() {
            let offset = if count > 1 {
                index as f32 / (count - 1) as f32
            } else {
                0.0
            };
            stops[index] = GradientStop::new(offset, *color);
        }
        Self::new(kind, &stops[..count])
    }

    pub fn linear(from: Point, to: Point, colors: &[Color]) -> Self {
        Self::even(GradientKind::Linear { from, to }, colors)
    }

    pub fn radial(center: Point, radius: f32, colors: &[Color]) -> Self {
        Self::even(GradientKind::Radial { center, radius }, colors)
    }

    pub fn angular(center: Point, start: f32, colors: &[Color]) -> Self {
        Self::even(GradientKind::Angular { center, start }, colors)
    }

    pub fn stops(&self) -> &[GradientStop] {
        &self.stops[..self.count]
    }

    /// Gradient parameter at a point, before clamping.
    pub fn parameter(&self, x: f32, y: f32) -> f32 {
        match self.kind {
            GradientKind::Linear { from, to } => {
                let (ex, ey) = (to.x - from.x, to.y - from.y);
                let length_sq = ex * ex + ey * ey;
                if length_sq > 0.0 {
                    ((x - from.x) * ex + (y - from.y) * ey) / length_sq
                } else {
                    0.0
                }
            }
            GradientKind::Radial { center, radius } => {
                if radius > 0.0 {
                    math::length(x - center.x, y - center.y) / radius
                } else {
                    1.0
                }
            }
            GradientKind::Angular { center, start } => {
                let turns = math::turns_clockwise_from_top(x - center.x, y - center.y) - start;
                let wrapped = turns - turns.floor();
                if wrapped >= 1.0 { 0.0 } else { wrapped }
            }
        }
    }

    /// Color at a point.
    pub fn color_at(&self, x: f32, y: f32) -> Color {
        self.sample(self.parameter(x, y))
    }

    /// Color at parameter `t` (clamped to `[0, 1]`).
    pub fn sample(&self, t: f32) -> Color {
        let stops = self.stops();
        let Some(first) = stops.first() else {
            return Color::TRANSPARENT;
        };
        let t = t.clamp(0.0, 1.0);
        if t <= first.offset {
            return first.color;
        }
        for pair in stops.windows(2) {
            let (a, b) = (pair[0], pair[1]);
            if t <= b.offset {
                let span = b.offset - a.offset;
                let local = if span > 0.0 {
                    (t - a.offset) / span
                } else {
                    1.0
                };
                return lerp_color(a.color, b.color, local);
            }
        }
        stops[stops.len() - 1].color
    }
}

/// What a shape is filled with.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Paint {
    Solid(Color),
    Gradient(Gradient),
}

impl Paint {
    pub fn color_at(&self, x: f32, y: f32) -> Color {
        match self {
            Self::Solid(color) => *color,
            Self::Gradient(gradient) => gradient.color_at(x, y),
        }
    }
}

impl From<Color> for Paint {
    fn from(color: Color) -> Self {
        Self::Solid(color)
    }
}

impl From<Gradient> for Paint {
    fn from(gradient: Gradient) -> Self {
        Self::Gradient(gradient)
    }
}

/// Straight-alpha interpolation, `t` in `[0, 1]`, rounded to nearest.
pub fn lerp_color(a: Color, b: Color, t: f32) -> Color {
    let t = t.clamp(0.0, 1.0);
    let channel = |x: u8, y: u8| -> u8 {
        let value = f32::from(x) + (f32::from(y) - f32::from(x)) * t;
        (value + 0.5) as u8
    };
    Color::rgba(
        channel(a.r, b.r),
        channel(a.g, b.g),
        channel(a.b, b.b),
        channel(a.a, b.a),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const RED: Color = Color::rgb(255, 0, 0);
    const BLUE: Color = Color::rgb(0, 0, 255);

    #[test]
    fn linear_gradient_hits_stops_and_midpoint() {
        let g = Gradient::linear(Point::new(0.0, 0.0), Point::new(100.0, 0.0), &[RED, BLUE]);
        assert_eq!(g.color_at(-5.0, 3.0), RED);
        assert_eq!(g.color_at(0.0, 50.0), RED);
        assert_eq!(g.color_at(100.0, 0.0), BLUE);
        assert_eq!(g.color_at(150.0, 0.0), BLUE);
        assert_eq!(g.color_at(50.0, 7.0), Color::rgb(128, 0, 128));
    }

    #[test]
    fn three_stops_interpolate_piecewise() {
        let g = Gradient::linear(
            Point::new(0.0, 0.0),
            Point::new(0.0, 100.0),
            &[RED, Color::WHITE, BLUE],
        );
        assert_eq!(g.color_at(0.0, 50.0), Color::WHITE);
        assert_eq!(g.color_at(0.0, 25.0), Color::rgb(255, 128, 128));
        assert_eq!(g.color_at(0.0, 75.0), Color::rgb(128, 128, 255));
    }

    #[test]
    fn radial_gradient_depends_on_distance_only() {
        let g = Gradient::radial(Point::new(50.0, 50.0), 40.0, &[RED, BLUE]);
        assert_eq!(g.color_at(50.0, 50.0), RED);
        assert_eq!(g.color_at(90.0, 50.0), g.color_at(50.0, 10.0));
        assert_eq!(g.color_at(200.0, 200.0), BLUE);
    }

    #[test]
    fn angular_gradient_starts_at_top_and_turns_clockwise() {
        let g = Gradient::angular(Point::new(0.0, 0.0), 0.0, &[RED, BLUE, RED]);
        assert_eq!(g.color_at(0.0, -10.0), RED);
        assert_eq!(
            g.color_at(0.0, 10.0),
            BLUE,
            "half a turn reaches the middle stop"
        );
        let quarter = g.color_at(10.0, 0.0);
        assert!(quarter.r > 120 && quarter.r < 136 && quarter.b > 120 && quarter.b < 136);
        // Starting a quarter turn later moves the colors.
        let shifted = Gradient::angular(Point::new(0.0, 0.0), 0.25, &[RED, BLUE, RED]);
        assert_eq!(shifted.color_at(10.0, 0.0), RED);
    }

    #[test]
    fn stops_are_capped_and_empty_is_transparent() {
        let many = [RED; 9];
        assert_eq!(
            Gradient::linear(Point::default(), Point::new(1.0, 0.0), &many)
                .stops()
                .len(),
            6
        );
        let empty = Gradient::new(
            GradientKind::Linear {
                from: Point::default(),
                to: Point::new(1.0, 0.0),
            },
            &[],
        );
        assert_eq!(empty.sample(0.5), Color::TRANSPARENT);
    }

    #[test]
    fn lerp_interpolates_alpha_too() {
        let a = Color::rgba(0, 0, 0, 0);
        let b = Color::rgba(255, 255, 255, 255);
        assert_eq!(lerp_color(a, b, 0.5), Color::rgba(128, 128, 128, 128));
        assert_eq!(lerp_color(a, b, 2.0), b);
    }
}
