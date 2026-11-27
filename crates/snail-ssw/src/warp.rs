//! CPU reference of the headset synthesis (plan §2.4): a regular mesh with a
//! vertex per block corner, each displaced by `r · mv`, rasterized over the
//! unwarped frame with a depth test (−|mv| heuristic until PR-10 brings
//! estimated depth). The Vulkan graphics pipeline of PR-8 draws the same
//! mesh; this module defines the expected pixels.

use crate::field::MotionField;
use crate::plane::{Plane, PlaneRef};

/// One mesh vertex: where it samples the source and where it lands.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MeshVertex {
    /// Source position in frame pixels.
    pub src: [f32; 2],
    /// Destination position in frame pixels.
    pub dst: [f32; 2],
    /// Depth key: larger is nearer (|mv| in encoded pixels).
    pub depth: f32,
}

/// Builds the `(grid_w + 1) × (grid_h + 1)` vertex grid of one eye, row-major.
///
/// `frame_width/height` is the frame being warped and `pixels_per_encoded`
/// its scale relative to the encoded eye (1.0 on the headset, 0.5 for the
/// ½-res luma in the lab). Corner vectors average the adjacent *confident*
/// blocks; corners with none stay put.
pub fn build_mesh(
    field: &MotionField,
    eye: usize,
    frame_width: usize,
    frame_height: usize,
    pixels_per_encoded: f32,
    ratio: f32,
) -> Vec<MeshVertex> {
    let s = field.shape();
    let (gw, gh) = (usize::from(s.grid_w()), usize::from(s.grid_h()));
    let block = f32::from(s.block_px()) * pixels_per_encoded;
    let mut out = Vec::with_capacity((gw + 1) * (gh + 1));
    for cy in 0..=gh {
        for cx in 0..=gw {
            let mut sum = [0f32; 2];
            let mut n = 0;
            for by in cy.saturating_sub(1)..(cy + 1).min(gh) {
                for bx in cx.saturating_sub(1)..(cx + 1).min(gw) {
                    if field.confidence()[s.index(eye, bx, by)] == 0 {
                        continue;
                    }
                    let v = field.effective_px(eye, bx, by);
                    sum[0] += v[0];
                    sum[1] += v[1];
                    n += 1;
                }
            }
            let mv = if n == 0 {
                [0.0; 2]
            } else {
                [sum[0] / n as f32, sum[1] / n as f32]
            };
            let src = [
                (cx as f32 * block).min(frame_width as f32),
                (cy as f32 * block).min(frame_height as f32),
            ];
            out.push(MeshVertex {
                src,
                dst: [
                    src[0] + ratio * mv[0] * pixels_per_encoded,
                    src[1] + ratio * mv[1] * pixels_per_encoded,
                ],
                depth: (mv[0] * mv[0] + mv[1] * mv[1]).sqrt(),
            });
        }
    }
    out
}

/// Synthesizes one eye: `frame` extrapolated by `ratio` source intervals.
pub fn mesh_warp(
    frame: PlaneRef<'_>,
    field: &MotionField,
    eye: usize,
    pixels_per_encoded: f32,
    ratio: f32,
) -> Plane {
    let (width, height) = (frame.width(), frame.height());
    let mut out = frame.to_owned();
    let mut zbuf = vec![-1.0f32; width * height];
    let s = field.shape();
    let (gw, gh) = (usize::from(s.grid_w()), usize::from(s.grid_h()));
    let mesh = build_mesh(field, eye, width, height, pixels_per_encoded, ratio);
    let v = |x: usize, y: usize| mesh[y * (gw + 1) + x];
    for cy in 0..gh {
        for cx in 0..gw {
            let (a, b, c, d) = (v(cx, cy), v(cx + 1, cy), v(cx + 1, cy + 1), v(cx, cy + 1));
            for tri in [[a, b, c], [a, c, d]] {
                raster_triangle(frame, &mut out, &mut zbuf, tri);
            }
        }
    }
    out
}

fn raster_triangle(frame: PlaneRef<'_>, out: &mut Plane, zbuf: &mut [f32], tri: [MeshVertex; 3]) {
    let (width, height) = (out.width(), out.height());
    let [p0, p1, p2] = tri.map(|t| t.dst);
    let area = (p1[0] - p0[0]) * (p2[1] - p0[1]) - (p2[0] - p0[0]) * (p1[1] - p0[1]);
    if area.abs() < 1e-6 {
        return;
    }
    let min_x = p0[0].min(p1[0]).min(p2[0]).floor().max(0.0) as usize;
    let min_y = p0[1].min(p1[1]).min(p2[1]).floor().max(0.0) as usize;
    let max_x = (p0[0].max(p1[0]).max(p2[0]).ceil().max(0.0) as usize).min(width);
    let max_y = (p0[1].max(p1[1]).max(p2[1]).ceil().max(0.0) as usize).min(height);
    const EDGE: f32 = -1e-4;
    for y in min_y..max_y {
        for x in min_x..max_x {
            let (px, py) = (x as f32 + 0.5, y as f32 + 0.5);
            let w0 = ((p1[0] - px) * (p2[1] - py) - (p2[0] - px) * (p1[1] - py)) / area;
            let w1 = ((p2[0] - px) * (p0[1] - py) - (p0[0] - px) * (p2[1] - py)) / area;
            let w2 = 1.0 - w0 - w1;
            if w0 < EDGE || w1 < EDGE || w2 < EDGE {
                continue;
            }
            let depth = w0 * tri[0].depth + w1 * tri[1].depth + w2 * tri[2].depth;
            let i = y * width + x;
            if depth <= zbuf[i] {
                continue;
            }
            zbuf[i] = depth;
            let sx = w0 * tri[0].src[0] + w1 * tri[1].src[0] + w2 * tri[2].src[0];
            let sy = w0 * tri[0].src[1] + w1 * tri[1].src[1] + w2 * tri[2].src[1];
            *out.at_mut(x, y) = frame.sample(sx, sy).round().clamp(0.0, 255.0) as u8;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::field::{FieldShape, MotionField};
    use crate::testscene::textured;

    fn uniform(shape: FieldShape, v: [i8; 2]) -> MotionField {
        let mut field = MotionField::zeroed(shape);
        for eye in 0..usize::from(shape.eyes()) {
            for by in 0..usize::from(shape.grid_h()) {
                for bx in 0..usize::from(shape.grid_w()) {
                    field.set(eye, bx, by, v, 3);
                }
            }
        }
        field
    }

    #[test]
    fn zero_field_or_zero_ratio_is_identity() {
        let frame = textured(64, 48, [0.0, 0.0], 1);
        let shape = FieldShape::covering(1, 64, 48, 16, 2).unwrap();
        assert_eq!(
            mesh_warp(frame.view(), &MotionField::zeroed(shape), 0, 1.0, 0.5),
            frame
        );
        assert_eq!(
            mesh_warp(frame.view(), &uniform(shape, [8, 2]), 0, 1.0, 0.0),
            frame
        );
    }

    #[test]
    fn uniform_motion_shifts_by_ratio_times_vector() {
        let frame = textured(64, 48, [0.0, 0.0], 2);
        let shape = FieldShape::covering(1, 64, 48, 16, 2).unwrap();
        // 4 encoded px right, 2 down (quant 2), half an interval → (2, 1).
        let out = mesh_warp(frame.view(), &uniform(shape, [8, 4]), 0, 1.0, 0.5);
        for y in 4..44 {
            for x in 4..60 {
                assert_eq!(
                    out.view().at(x, y),
                    frame.view().at(x - 2, y - 1),
                    "({x},{y})"
                );
            }
        }
        // Uncovered left/top strip keeps the original pixels.
        assert_eq!(out.view().at(0, 20), frame.view().at(0, 20));
    }

    #[test]
    fn pixels_per_encoded_scales_the_mesh() {
        let frame = textured(32, 24, [0.0, 0.0], 3);
        let shape = FieldShape::covering(1, 64, 48, 16, 2).unwrap();
        // 8 encoded px → 4 frame px at half resolution, ratio 0.5 → 2 px.
        let out = mesh_warp(frame.view(), &uniform(shape, [16, 0]), 0, 0.5, 0.5);
        for y in 2..22 {
            for x in 4..30 {
                assert_eq!(out.view().at(x, y), frame.view().at(x - 2, y));
            }
        }
    }

    #[test]
    fn mesh_corners_ignore_unconfident_blocks_and_faster_motion_wins() {
        let shape = FieldShape::new(1, 2, 1, 16, 2).unwrap();
        let mut field = MotionField::zeroed(shape);
        field.set(0, 0, 0, [4, 0], 3);
        field.set(0, 1, 0, [40, 0], 0);
        let mesh = build_mesh(&field, 0, 32, 16, 1.0, 1.0);
        assert_eq!(mesh.len(), 6);
        assert_eq!(mesh[1].dst, [18.0, 0.0]); // shared corner: only block 0 counts
        assert_eq!(mesh[2].dst, [32.0, 0.0]); // corner of the unconfident block stays
        assert_eq!(mesh[0].depth, 2.0);
    }
}
