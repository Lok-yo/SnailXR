//! Coverage rasterizer for glyph outlines.
//!
//! Signed-area accumulation: every line deposits, per scanline, the exact
//! area it covers to its right; a running sum over the buffer then yields
//! each pixel's coverage (nonzero winding, magnitude clamped to 1).
//! Quadratics are flattened adaptively before accumulation.

/// Accumulates outline area into an 8-bit coverage mask.
pub(crate) struct Rasterizer {
    width: usize,
    height: usize,
    /// One spare cell: lines touching the right edge spill into it.
    area: Vec<f32>,
}

impl Rasterizer {
    pub(crate) fn new(width: usize, height: usize) -> Self {
        Self {
            width,
            height,
            area: vec![0.0; width * height + 2],
        }
    }

    /// Adds a line in mask pixels (y down). Points must satisfy
    /// `0 <= x <= width - 1` (callers pad masks by one pixel).
    pub(crate) fn line(&mut self, from: [f32; 2], to: [f32; 2]) {
        if from[1] == to[1] {
            return;
        }
        let (direction, top, bottom) = if from[1] < to[1] {
            (1.0, from, to)
        } else {
            (-1.0, to, from)
        };
        let dxdy = (bottom[0] - top[0]) / (bottom[1] - top[1]);
        let mut x = top[0];
        if top[1] < 0.0 {
            x -= top[1] * dxdy;
        }
        let first_row = top[1].max(0.0) as usize;
        let last_row = (bottom[1].ceil().max(0.0) as usize).min(self.height);
        for row in first_row..last_row {
            let row_top = (row as f32).max(top[1]);
            let row_bottom = ((row + 1) as f32).min(bottom[1]);
            let dy = row_bottom - row_top;
            let x_next = x + dxdy * dy;
            let d = dy * direction;
            let (x0, x1) = if x < x_next { (x, x_next) } else { (x_next, x) };
            let line_start = row * self.width;
            let x0_floor = x0.floor();
            let x0_index = x0_floor.max(0.0) as usize;
            let x1_ceil = x1.ceil();
            let x1_index = x1_ceil.max(0.0) as usize;
            if x1_index <= x0_index + 1 {
                // Both ends inside one pixel column: split by the mean x.
                let mean = 0.5 * (x + x_next) - x0_floor;
                self.add(line_start + x0_index, d - d * mean);
                self.add(line_start + x0_index + 1, d * mean);
            } else {
                let inverse_width = 1.0 / (x1 - x0);
                let x0_fraction = x0 - x0_floor;
                let first_area = 0.5 * inverse_width * (1.0 - x0_fraction) * (1.0 - x0_fraction);
                let x1_fraction = x1 - x1_ceil + 1.0;
                let last_area = 0.5 * inverse_width * x1_fraction * x1_fraction;
                self.add(line_start + x0_index, d * first_area);
                if x1_index == x0_index + 2 {
                    self.add(
                        line_start + x0_index + 1,
                        d * (1.0 - first_area - last_area),
                    );
                } else {
                    let second = inverse_width * (1.5 - x0_fraction);
                    self.add(line_start + x0_index + 1, d * (second - first_area));
                    for column in x0_index + 2..x1_index - 1 {
                        self.add(line_start + column, d * inverse_width);
                    }
                    let before_last = second + (x1_index - x0_index - 3) as f32 * inverse_width;
                    self.add(
                        line_start + x1_index - 1,
                        d * (1.0 - before_last - last_area),
                    );
                }
                self.add(line_start + x1_index, d * last_area);
            }
            x = x_next;
        }
    }

    #[inline]
    fn add(&mut self, index: usize, value: f32) {
        if let Some(cell) = self.area.get_mut(index) {
            *cell += value;
        }
    }

    /// Adds a quadratic Bézier, flattened so the chord error stays ~1/8 px.
    pub(crate) fn quad(&mut self, p0: [f32; 2], control: [f32; 2], p2: [f32; 2]) {
        let dx = p0[0] - 2.0 * control[0] + p2[0];
        let dy = p0[1] - 2.0 * control[1] + p2[1];
        let deviation = dx * dx + dy * dy;
        if deviation < 1.0 / 3.0 {
            self.line(p0, p2);
            return;
        }
        // Segments ∝ sqrt(curvature): n = 1 + floor((3·dev²)^(1/4)).
        let segments = 1 + (3.0 * deviation).sqrt().sqrt() as u32;
        let step = 1.0 / segments as f32;
        let mut previous = p0;
        for index in 1..=segments {
            let t = if index == segments {
                1.0
            } else {
                index as f32 * step
            };
            let u = 1.0 - t;
            let point = [
                u * u * p0[0] + 2.0 * u * t * control[0] + t * t * p2[0],
                u * u * p0[1] + 2.0 * u * t * control[1] + t * t * p2[1],
            ];
            self.line(previous, point);
            previous = point;
        }
    }

    /// Prefix-sums the area into coverage bytes (`width × height`).
    pub(crate) fn coverage(&self) -> Vec<u8> {
        let mut sum = 0.0_f32;
        self.area[..self.width * self.height]
            .iter()
            .map(|value| {
                sum += value;
                (sum.abs().min(1.0) * 255.0 + 0.5) as u8
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn square(r: &mut Rasterizer, x0: f32, y0: f32, x1: f32, y1: f32) {
        r.line([x0, y0], [x1, y0]);
        r.line([x1, y0], [x1, y1]);
        r.line([x1, y1], [x0, y1]);
        r.line([x0, y1], [x0, y0]);
    }

    #[test]
    fn axis_aligned_square_is_exact() {
        let mut r = Rasterizer::new(8, 8);
        square(&mut r, 2.0, 2.0, 6.0, 6.0);
        let mask = r.coverage();
        for y in 0..8 {
            for x in 0..8 {
                let inside = (2..6).contains(&x) && (2..6).contains(&y);
                assert_eq!(mask[y * 8 + x], if inside { 255 } else { 0 }, "{x},{y}");
            }
        }
    }

    #[test]
    fn half_pixel_edges_give_half_coverage_and_winding_is_irrelevant() {
        let mut clockwise = Rasterizer::new(8, 8);
        square(&mut clockwise, 2.5, 2.0, 5.5, 6.0);
        let mut counter = Rasterizer::new(8, 8);
        counter.line([2.5, 2.0], [2.5, 6.0]);
        counter.line([2.5, 6.0], [5.5, 6.0]);
        counter.line([5.5, 6.0], [5.5, 2.0]);
        counter.line([5.5, 2.0], [2.5, 2.0]);
        let a = clockwise.coverage();
        assert_eq!(a, counter.coverage());
        assert_eq!(a[3 * 8 + 2], 128);
        assert_eq!(a[3 * 8 + 3], 255);
        assert_eq!(a[3 * 8 + 5], 128);
    }

    #[test]
    fn total_coverage_matches_polygon_area() {
        let mut r = Rasterizer::new(32, 32);
        // Triangle with area 0.5 * 20 * 18 = 180 px².
        r.line([4.3, 3.7], [24.3, 3.7]);
        r.line([24.3, 3.7], [10.1, 21.7]);
        r.line([10.1, 21.7], [4.3, 3.7]);
        let total: f32 = r.coverage().iter().map(|&c| f32::from(c) / 255.0).sum();
        assert!((total - 180.0).abs() < 1.0, "{total}");
    }

    #[test]
    fn quadratic_shape_area_is_exact() {
        let mut r = Rasterizer::new(40, 40);
        let (cx, cy, radius) = (20.0, 20.0, 15.0);
        // Four quadratic arcs with controls at the square corners. The exact
        // area is the inner diamond plus four parabolic bulges, each 2/3 of
        // the triangle it spans.
        let points = [
            [cx + radius, cy],
            [cx, cy + radius],
            [cx - radius, cy],
            [cx, cy - radius],
        ];
        let controls = [
            [cx + radius, cy + radius],
            [cx - radius, cy + radius],
            [cx - radius, cy - radius],
            [cx + radius, cy - radius],
        ];
        for i in 0..4 {
            r.quad(points[i], controls[i], points[(i + 1) % 4]);
        }
        let diamond = 2.0 * radius * radius;
        let bulges = 4.0 * (2.0 / 3.0) * (0.5 * radius * radius);
        let exact = diamond + bulges;
        let total: f32 = r.coverage().iter().map(|&c| f32::from(c) / 255.0).sum();
        // Seven chords per arc lose ≈ bulge/n² each (max chord error 0.05 px).
        assert!(total < exact && exact - total < 8.0, "{total} vs {exact}");
    }
}
