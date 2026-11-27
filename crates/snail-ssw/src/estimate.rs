//! CPU reference of the PC motion estimator (plan §2.2): head-compensated,
//! hierarchical 3-D Recursive Search (de Haan) block matching with a small
//! exhaustive search at the coarsest level, sub-pixel updates at the finest,
//! confidence, vector-median filtering and scene-cut detection.
//!
//! The Vulkan compute version (`snail-gpu`, PR-5) runs [`Scan::Parallel`],
//! the data-parallel form of the recursive passes, and its tests compare it
//! with this reference. Vectors are tracked internally in quarter pixels of
//! the *input* plane (`qpel`), so values carry across pyramid levels
//! unchanged.

use crate::field::{FieldError, FieldShape, MotionField};
use crate::geometry::{prewarp_rotation, EyeIntrinsics, Quat};
use crate::plane::{Plane, PlaneRef};

/// Order of the 3DRS recursive passes.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Scan {
    /// Meandering scan (de Haan): each block sees the vectors its spatial
    /// predecessors chose **in the same pass**. Converges fastest, but it is
    /// sequential.
    #[default]
    Sequential,
    /// Every block of a pass reads the vectors of the **previous** pass
    /// (ping-pong), so all blocks run at once, as on the GPU. The update
    /// candidate of each block is a fixed function of `(pass, level, block)`
    /// ([`parallel_update`]). Since good updates cannot spread within a
    /// pass, each block also tries an update of its own vector, and level 0
    /// ends with a deterministic ½- then ¼-pixel refinement.
    Parallel,
}

/// Tunables. Defaults are the starting point for the ssw-lab sweeps (PR-3).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct EstimatorConfig {
    /// Block side in **encoded** pixels (8, 16 or 32).
    pub block_px: u8,
    /// Wire vector subdivisions per encoded pixel (1, 2 or 4).
    pub quant: u8,
    /// Encoded pixels per input pixel (1, or 2 for the ½-res luma).
    pub plane_scale: u8,
    /// Pyramid levels, 1..=4.
    pub levels: u8,
    /// Alternating-direction 3DRS passes per level.
    pub passes: u8,
    /// Exhaustive search radius at the coarsest level, in that level's pixels.
    pub coarse_search_radius: i32,
    /// Smallest matching window side, in pixels of the level being searched.
    pub min_window: usize,
    /// Penalty (mean abs diff units) for coarse-level and temporal candidates.
    pub penalty_predicted: f32,
    /// Penalty for random-update candidates.
    pub penalty_update: f32,
    /// Residual (mean abs diff) upper bounds for confidence 3, 2 and 1.
    pub confidence_residual: [f32; 3],
    /// Blocks whose standard deviation is below this are "flat" (confidence 1 at most).
    pub flat_stddev: f32,
    /// Blocks with more than this fraction of pixels outside the previous view get confidence 0.
    pub max_invalid_fraction: f32,
    /// Mean motion-compensated residual above which the frame is always a
    /// scene cut.
    pub scene_cut_residual: f32,
    /// Content-relative cut test: residual / block texture (standard
    /// deviation) above which the frame is a cut, if the residual is also
    /// above [`Self::scene_cut_floor`]. A good match leaves a residual far
    /// below the texture; unrelated content does not.
    pub scene_cut_relative: f32,
    /// Absolute residual the relative test also requires, so low-contrast
    /// noise does not trigger it.
    pub scene_cut_floor: f32,
    /// Mean luma change above which the frame is a fade/cut.
    pub scene_cut_luma_delta: f32,
    /// Force the outermost block ring to confidence 0 (plan §2.7).
    pub zero_border: bool,
    /// Recursive pass order.
    pub scan: Scan,
}

impl Default for EstimatorConfig {
    fn default() -> Self {
        Self {
            block_px: 16,
            quant: 2,
            plane_scale: 2,
            levels: 3,
            passes: 2,
            coarse_search_radius: 4,
            min_window: 4,
            penalty_predicted: 0.25,
            penalty_update: 1.0,
            confidence_residual: [3.0, 8.0, 20.0],
            flat_stddev: 2.0,
            max_invalid_fraction: 0.25,
            scene_cut_residual: 30.0,
            scene_cut_relative: 0.4,
            scene_cut_floor: 8.0,
            scene_cut_luma_delta: 40.0,
            zero_border: true,
            scan: Scan::Sequential,
        }
    }
}

/// One eye of the input, at input resolution (`encoded / plane_scale`).
#[derive(Clone, Copy, Debug)]
pub struct EyeInput<'a> {
    /// Previous frame's luma.
    pub previous: PlaneRef<'a>,
    /// Current frame's luma.
    pub current: PlaneRef<'a>,
    /// Projection of this eye (any resolution; it is rescaled).
    pub intrinsics: EyeIntrinsics,
}

/// Why estimation could not run.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EstimateError {
    /// No eyes, more than two, or eyes of different sizes.
    Eyes,
    /// Previous and current planes differ in size.
    SizeMismatch,
    /// Configuration out of range.
    Config,
    /// The resulting field shape is invalid.
    Field(FieldError),
}

/// Estimator output.
#[derive(Clone, Debug, PartialEq)]
pub struct Estimate {
    /// Quantized field for the wire.
    pub field: MotionField,
    /// RFC-0007 `SCENE_CUT`.
    pub scene_cut: bool,
    /// Mean motion-compensated residual over all blocks (diagnostics).
    pub mean_residual: f32,
    /// Mean block texture (standard deviation of the current frame) over the
    /// same blocks, the reference of the relative cut test.
    pub mean_texture: f32,
}

/// Random-update offsets of the recursive passes, in qpel of the level being
/// searched (multiplied by `2^level`).
pub const UPDATES: [[i32; 2]; 16] = [
    [0, 4],
    [0, -4],
    [4, 0],
    [-4, 0],
    [0, 8],
    [0, -8],
    [12, 0],
    [-12, 0],
    [1, 0],
    [-1, 0],
    [0, 1],
    [0, -1],
    [2, 0],
    [-2, 0],
    [0, 2],
    [0, -2],
];

/// Estimates the head-compensated scene motion from `previous` to `current`.
///
/// `temporal` is the previous frame's field (same shape) used as an extra
/// 3DRS candidate; pass `None` after a reset.
pub fn estimate(
    eyes: &[EyeInput<'_>],
    previous_q: Quat,
    current_q: Quat,
    config: &EstimatorConfig,
    temporal: Option<&MotionField>,
) -> Result<Estimate, EstimateError> {
    if eyes.is_empty() || eyes.len() > 2 {
        return Err(EstimateError::Eyes);
    }
    if !matches!(config.plane_scale, 1 | 2)
        || !(1..=4).contains(&config.levels)
        || config.passes == 0
        || config.coarse_search_radius < 0
        || config.min_window == 0
        || !u32::from(config.block_px).is_multiple_of(u32::from(config.plane_scale))
    {
        return Err(EstimateError::Config);
    }
    let (w, h) = (eyes[0].current.width(), eyes[0].current.height());
    for eye in eyes {
        if (eye.current.width(), eye.current.height()) != (w, h) {
            return Err(EstimateError::Eyes);
        }
        if (eye.previous.width(), eye.previous.height()) != (w, h) {
            return Err(EstimateError::SizeMismatch);
        }
    }
    let scale = usize::from(config.plane_scale);
    let shape = FieldShape::covering(
        eyes.len() as u8,
        w * scale,
        h * scale,
        config.block_px,
        config.quant,
    )
    .map_err(EstimateError::Field)?;
    let temporal = temporal.filter(|t| t.shape() == shape);

    let outputs: Vec<EyeRaw> = eyes
        .iter()
        .enumerate()
        .map(|(eye_index, eye)| {
            estimate_eye(
                eye, eye_index, shape, previous_q, current_q, config, temporal,
            )
        })
        .collect();
    Ok(finish(shape, config, &outputs))
}

/// Raw per-eye result of the block stages, before quantization: what the GPU
/// estimator reads back.
#[derive(Clone, Debug, PartialEq)]
pub struct EyeRaw {
    /// Median-filtered vectors, qpel of the input plane, row-major blocks.
    pub vectors: Vec<[i32; 2]>,
    /// Confidence 0..=3 per block.
    pub confidence: Vec<u8>,
    /// Mean motion-compensated residual over the blocks.
    pub mean_residual: f32,
    /// Mean block standard deviation of the current frame.
    pub mean_texture: f32,
    /// |mean(current) − mean(pre-warped previous)|.
    pub luma_delta: f32,
}

/// Quantizes the eyes into a wire field and decides `SCENE_CUT`; shared by
/// the CPU reference and the GPU estimator.
///
/// # Panics
///
/// If an eye's arrays do not hold `grid_w × grid_h` blocks.
pub fn finish(shape: FieldShape, config: &EstimatorConfig, eyes: &[EyeRaw]) -> Estimate {
    let blocks = usize::from(shape.grid_w()) * usize::from(shape.grid_h());
    let gw = usize::from(shape.grid_w());
    let from_qpel = f32::from(config.plane_scale) * f32::from(shape.quant()) / 4.0;
    let mut field = MotionField::zeroed(shape);
    let mut residual_sum = 0f64;
    let mut luma_delta = 0f64;
    let mut texture_sum = 0f64;
    for (eye_index, eye) in eyes.iter().enumerate() {
        assert!(eye.vectors.len() == blocks && eye.confidence.len() == blocks);
        for (i, (v, &c)) in eye.vectors.iter().zip(&eye.confidence).enumerate() {
            let q = [
                (v[0] as f32 * from_qpel).round(),
                (v[1] as f32 * from_qpel).round(),
            ];
            let (wire, c) = if c == 0 || q.iter().any(|c| *c < -128.0 || *c > 127.0) {
                ([0, 0], 0)
            } else {
                ([q[0] as i8, q[1] as i8], c)
            };
            field.set(eye_index, i % gw, i / gw, wire, c);
        }
        residual_sum += f64::from(eye.mean_residual);
        luma_delta += f64::from(eye.luma_delta);
        texture_sum += f64::from(eye.mean_texture);
    }
    let n = eyes.len().max(1) as f64;
    let mean_residual = (residual_sum / n) as f32;
    let mean_texture = (texture_sum / n) as f32;
    let relative_cut = mean_residual > config.scene_cut_floor
        && mean_residual > config.scene_cut_relative * mean_texture;
    let scene_cut = mean_residual > config.scene_cut_residual
        || relative_cut
        || (luma_delta / n) as f32 > config.scene_cut_luma_delta;
    Estimate {
        field,
        scene_cut,
        mean_residual,
        mean_texture,
    }
}

/// The previous field of `eye` as a temporal candidate, in qpel of the
/// input plane; blocks without confidence give a zero vector.
pub fn temporal_qpel(field: &MotionField, eye: usize, config: &EstimatorConfig) -> Vec<[i32; 2]> {
    let shape = field.shape();
    let blocks = usize::from(shape.grid_w()) * usize::from(shape.grid_h());
    let to_qpel = 4.0 / (f32::from(shape.quant()) * f32::from(config.plane_scale));
    (0..blocks)
        .map(|i| {
            let v = field.vectors()[eye * blocks + i];
            if field.confidence()[eye * blocks + i] == 0 {
                [0, 0]
            } else {
                [
                    (f32::from(v[0]) * to_qpel).round() as i32,
                    (f32::from(v[1]) * to_qpel).round() as i32,
                ]
            }
        })
        .collect()
}

/// Update candidate `k` of `block` in a [`Scan::Parallel`] pass, before the
/// `2^level` scale: `k` 0 and 1 update the horizontal and vertical
/// neighbors, 2 the block's own vector.
pub const fn parallel_update(pass: usize, level: usize, block: usize, k: usize) -> [i32; 2] {
    UPDATES[(pass * 7 + level * 3 + 5 * (3 * block + k)) % UPDATES.len()]
}

#[derive(Clone, Copy)]
struct Grid {
    gw: usize,
    gh: usize,
    /// Block side in input pixels at level 0.
    block: usize,
}

fn estimate_eye(
    eye: &EyeInput<'_>,
    eye_index: usize,
    shape: FieldShape,
    previous_q: Quat,
    current_q: Quat,
    config: &EstimatorConfig,
    temporal: Option<&MotionField>,
) -> EyeRaw {
    let current = eye.current.to_owned();
    let (width, height) = (current.width(), current.height());
    let (mut warped, valid) = prewarp_rotation(eye.previous, eye.intrinsics, previous_q, current_q);
    // Pixels with no source take the current value, which biases the border
    // toward zero motion instead of matching black.
    for y in 0..height {
        for x in 0..width {
            if !valid[y * width + x] {
                *warped.at_mut(x, y) = current.view().at(x, y);
            }
        }
    }
    let luma_delta = (mean(&current) - mean(&warped)).abs();

    let grid = Grid {
        gw: usize::from(shape.grid_w()),
        gh: usize::from(shape.grid_h()),
        block: usize::from(config.block_px) / usize::from(config.plane_scale),
    };
    let mut cur_pyr = vec![current];
    let mut prev_pyr = vec![warped];
    for _ in 1..config.levels {
        let c = Plane::downsample(cur_pyr.last().unwrap().view());
        let p = Plane::downsample(prev_pyr.last().unwrap().view());
        cur_pyr.push(c);
        prev_pyr.push(p);
    }

    let temporal_qpel = temporal.map(|t| temporal_qpel(t, eye_index, config));

    let mut vectors = vec![[0i32; 2]; grid.gw * grid.gh];
    for level in (0..usize::from(config.levels)).rev() {
        let cur = &cur_pyr[level];
        let prev = &prev_pyr[level];
        let coarse = vectors.clone();
        if level + 1 == usize::from(config.levels) {
            exhaustive(cur, prev, grid, level, config, &mut vectors);
        }
        for pass in 0..usize::from(config.passes) {
            match config.scan {
                Scan::Sequential => recursive_pass(
                    cur,
                    prev,
                    grid,
                    level,
                    pass,
                    config,
                    &coarse,
                    temporal_qpel.as_deref(),
                    &mut vectors,
                ),
                Scan::Parallel => {
                    vectors = parallel_pass(
                        cur,
                        prev,
                        grid,
                        level,
                        pass,
                        config,
                        &coarse,
                        temporal_qpel.as_deref(),
                        &vectors,
                    );
                }
            }
        }
    }

    if config.scan == Scan::Parallel {
        vectors = subpel_refine(&cur_pyr[0], &prev_pyr[0], grid, config, &vectors);
    }

    // Confidence on the finest level with the exact block window.
    let cur = &cur_pyr[0];
    let prev = &prev_pyr[0];
    let mut confidence = vec![0u8; grid.gw * grid.gh];
    let mut residual_sum = 0f64;
    let mut texture_sum = 0f64;
    for by in 0..grid.gh {
        for bx in 0..grid.gw {
            let i = by * grid.gw + bx;
            let win = window(grid, 0, bx, by, cur.width(), cur.height(), 1);
            let Some((x0, y0, x1, y1)) = win else {
                continue;
            };
            let residual = cost(cur, prev, (x0, y0, x1, y1), qpel_at_level(vectors[i], 0));
            residual_sum += f64::from(residual);
            let invalid = (y0..y1)
                .flat_map(|y| (x0..x1).map(move |x| (x, y)))
                .filter(|&(x, y)| !valid[y * width + x])
                .count() as f32
                / ((x1 - x0) * (y1 - y0)) as f32;
            let [t3, t2, t1] = config.confidence_residual;
            let mut c = if residual <= t3 {
                3
            } else if residual <= t2 {
                2
            } else if residual <= t1 {
                1
            } else {
                0
            };
            let texture = stddev(cur, (x0, y0, x1, y1));
            texture_sum += f64::from(texture);
            if c > 1 && texture < config.flat_stddev {
                c = 1;
            }
            if invalid > config.max_invalid_fraction {
                c = 0;
            }
            if config.zero_border && (bx == 0 || by == 0 || bx + 1 == grid.gw || by + 1 == grid.gh)
            {
                c = 0;
            }
            confidence[i] = c;
        }
    }
    EyeRaw {
        vectors: vector_median(&vectors, &confidence, grid),
        confidence,
        mean_residual: (residual_sum / (grid.gw * grid.gh) as f64) as f32,
        mean_texture: (texture_sum / (grid.gw * grid.gh) as f64) as f32,
        luma_delta,
    }
}

fn mean(plane: &Plane) -> f32 {
    let sum: u64 = plane.data().iter().map(|&v| u64::from(v)).sum();
    (sum as f64 / plane.data().len() as f64) as f32
}

/// Displacement in pixels of `level` for a level-0 qpel vector.
fn qpel_at_level(v: [i32; 2], level: usize) -> [f32; 2] {
    let d = 4.0 * (1u32 << level) as f32;
    [v[0] as f32 / d, v[1] as f32 / d]
}

/// Matching window of block `(bx, by)` at `level`, at least `min_window`
/// wide, clipped to the image. `None` when the block lies outside.
fn window(
    grid: Grid,
    level: usize,
    bx: usize,
    by: usize,
    width: usize,
    height: usize,
    min_window: usize,
) -> Option<(usize, usize, usize, usize)> {
    let side = (grid.block >> level).max(1);
    let grow = min_window.saturating_sub(side);
    let x0 = (bx * side).saturating_sub(grow / 2);
    let y0 = (by * side).saturating_sub(grow / 2);
    let x1 = (bx * side + side + grow - grow / 2).min(width);
    let y1 = (by * side + side + grow - grow / 2).min(height);
    (x0 < x1 && y0 < y1).then_some((x0, y0, x1, y1))
}

/// Mean absolute difference between `cur` and `prev` displaced by `-v` (pixels).
fn cost(cur: &Plane, prev: &Plane, win: (usize, usize, usize, usize), v: [f32; 2]) -> f32 {
    let (x0, y0, x1, y1) = win;
    let cv = cur.view();
    let pv = prev.view();
    let mut sum = 0f32;
    for y in y0..y1 {
        for x in x0..x1 {
            let p = pv.sample(x as f32 + 0.5 - v[0], y as f32 + 0.5 - v[1]);
            sum += (f32::from(cv.at(x, y)) - p).abs();
        }
    }
    sum / ((x1 - x0) * (y1 - y0)) as f32
}

fn stddev(plane: &Plane, win: (usize, usize, usize, usize)) -> f32 {
    let (x0, y0, x1, y1) = win;
    let v = plane.view();
    let n = ((x1 - x0) * (y1 - y0)) as f32;
    let mut s = 0f32;
    let mut s2 = 0f32;
    for y in y0..y1 {
        for x in x0..x1 {
            let p = f32::from(v.at(x, y));
            s += p;
            s2 += p * p;
        }
    }
    let m = s / n;
    (s2 / n - m * m).max(0.0).sqrt()
}

fn exhaustive(
    cur: &Plane,
    prev: &Plane,
    grid: Grid,
    level: usize,
    config: &EstimatorConfig,
    out: &mut [[i32; 2]],
) {
    let r = config.coarse_search_radius;
    let unit = 4 * (1i32 << level);
    for by in 0..grid.gh {
        for bx in 0..grid.gw {
            let Some(win) = window(
                grid,
                level,
                bx,
                by,
                cur.width(),
                cur.height(),
                config.min_window,
            ) else {
                continue;
            };
            let mut best = ([0i32; 2], cost(cur, prev, win, [0.0; 2]));
            for dy in -r..=r {
                for dx in -r..=r {
                    let c = cost(cur, prev, win, [dx as f32, dy as f32]);
                    if c < best.1 {
                        best = ([dx * unit, dy * unit], c);
                    }
                }
            }
            out[by * grid.gw + bx] = best.0;
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn recursive_pass(
    cur: &Plane,
    prev: &Plane,
    grid: Grid,
    level: usize,
    pass: usize,
    config: &EstimatorConfig,
    coarse: &[[i32; 2]],
    temporal: Option<&[[i32; 2]]>,
    vectors: &mut [[i32; 2]],
) {
    let forward = pass.is_multiple_of(2);
    let scale = 1i32 << level;
    let (gw, gh) = (grid.gw as isize, grid.gh as isize);
    let step: isize = if forward { 1 } else { -1 };
    let mut update_index = pass * 7 + level * 3;
    let rows: Vec<isize> = if forward {
        (0..gh).collect()
    } else {
        (0..gh).rev().collect()
    };
    for by in rows {
        let cols: Vec<isize> = if forward {
            (0..gw).collect()
        } else {
            (0..gw).rev().collect()
        };
        for bx in cols {
            let i = (by * gw + bx) as usize;
            let Some(win) = window(
                grid,
                level,
                bx as usize,
                by as usize,
                cur.width(),
                cur.height(),
                config.min_window,
            ) else {
                continue;
            };
            let at = |x: isize, y: isize, src: &[[i32; 2]]| -> Option<[i32; 2]> {
                (x >= 0 && y >= 0 && x < gw && y < gh).then(|| src[(y * gw + x) as usize])
            };
            let s1 = at(bx - step, by, vectors);
            let s2 = at(bx, by - step, vectors);
            let mut candidates: Vec<([i32; 2], f32)> = vec![([0, 0], 0.0), (vectors[i], 0.0)];
            for s in [s1, s2].into_iter().flatten() {
                candidates.push((s, 0.0));
                let u = UPDATES[update_index % UPDATES.len()];
                update_index += 5;
                candidates.push((
                    [s[0] + u[0] * scale, s[1] + u[1] * scale],
                    config.penalty_update,
                ));
            }
            candidates.push((coarse[i], config.penalty_predicted));
            if let Some(c) = at(bx + step, by + step, coarse) {
                candidates.push((c, config.penalty_predicted));
            }
            if let Some(t) = temporal {
                candidates.push((t[i], config.penalty_predicted));
            }
            let mut best = (vectors[i], f32::INFINITY);
            for (v, penalty) in candidates {
                let c = cost(cur, prev, win, qpel_at_level(v, level)) + penalty;
                if c < best.1 {
                    best = (v, c);
                }
            }
            vectors[i] = best.0;
        }
    }
}

/// [`Scan::Parallel`] pass: every block reads `input` (the previous pass)
/// and the result is a new field.
#[allow(clippy::too_many_arguments)]
fn parallel_pass(
    cur: &Plane,
    prev: &Plane,
    grid: Grid,
    level: usize,
    pass: usize,
    config: &EstimatorConfig,
    coarse: &[[i32; 2]],
    temporal: Option<&[[i32; 2]]>,
    input: &[[i32; 2]],
) -> Vec<[i32; 2]> {
    let step: isize = if pass.is_multiple_of(2) { 1 } else { -1 };
    let scale = 1i32 << level;
    let (gw, gh) = (grid.gw as isize, grid.gh as isize);
    let at = |x: isize, y: isize, src: &[[i32; 2]]| -> Option<[i32; 2]> {
        (x >= 0 && y >= 0 && x < gw && y < gh).then(|| src[(y * gw + x) as usize])
    };
    let mut out = input.to_vec();
    for by in 0..gh {
        for bx in 0..gw {
            let i = (by * gw + bx) as usize;
            let Some(win) = window(
                grid,
                level,
                bx as usize,
                by as usize,
                cur.width(),
                cur.height(),
                config.min_window,
            ) else {
                continue;
            };
            let own = parallel_update(pass, level, i, 2);
            let mut candidates: Vec<([i32; 2], f32)> = vec![
                ([0, 0], 0.0),
                (input[i], 0.0),
                // Without in-pass propagation, each block also refines its
                // own vector (the GPU form of 3DRS).
                (
                    [input[i][0] + own[0] * scale, input[i][1] + own[1] * scale],
                    config.penalty_update,
                ),
            ];
            for (k, s) in [at(bx - step, by, input), at(bx, by - step, input)]
                .into_iter()
                .enumerate()
            {
                let Some(s) = s else { continue };
                candidates.push((s, 0.0));
                let u = parallel_update(pass, level, i, k);
                candidates.push((
                    [s[0] + u[0] * scale, s[1] + u[1] * scale],
                    config.penalty_update,
                ));
            }
            candidates.push((coarse[i], config.penalty_predicted));
            if let Some(c) = at(bx + step, by + step, coarse) {
                candidates.push((c, config.penalty_predicted));
            }
            if let Some(t) = temporal {
                candidates.push((t[i], config.penalty_predicted));
            }
            let mut best = (input[i], f32::INFINITY);
            for (v, penalty) in candidates {
                let c = cost(cur, prev, win, qpel_at_level(v, level)) + penalty;
                if c < best.1 {
                    best = (v, c);
                }
            }
            out[i] = best.0;
        }
    }
    out
}

/// Deterministic sub-pixel refinement of [`Scan::Parallel`] at level 0:
/// around each block's vector, the 8 neighbors at ½ px and then at ¼ px
/// (row by row, first strictly better wins).
fn subpel_refine(
    cur: &Plane,
    prev: &Plane,
    grid: Grid,
    config: &EstimatorConfig,
    input: &[[i32; 2]],
) -> Vec<[i32; 2]> {
    let mut out = input.to_vec();
    for by in 0..grid.gh {
        for bx in 0..grid.gw {
            let i = by * grid.gw + bx;
            let Some(win) = window(
                grid,
                0,
                bx,
                by,
                cur.width(),
                cur.height(),
                config.min_window,
            ) else {
                continue;
            };
            let mut best = (input[i], cost(cur, prev, win, qpel_at_level(input[i], 0)));
            for step in [2, 1] {
                let center = best.0;
                for dy in -1..=1 {
                    for dx in -1..=1 {
                        if dx == 0 && dy == 0 {
                            continue;
                        }
                        let v = [center[0] + dx * step, center[1] + dy * step];
                        let c = cost(cur, prev, win, qpel_at_level(v, 0));
                        if c < best.1 {
                            best = (v, c);
                        }
                    }
                }
            }
            out[i] = best.0;
        }
    }
    out
}

/// 3×3 vector median among confident blocks; unconfident blocks keep their
/// vector (they are zeroed at quantization).
fn vector_median(vectors: &[[i32; 2]], confidence: &[u8], grid: Grid) -> Vec<[i32; 2]> {
    let mut out = vectors.to_vec();
    for by in 0..grid.gh {
        for bx in 0..grid.gw {
            let i = by * grid.gw + bx;
            if confidence[i] == 0 {
                continue;
            }
            let mut neighbors = Vec::with_capacity(9);
            for dy in -1isize..=1 {
                for dx in -1isize..=1 {
                    let (x, y) = (bx as isize + dx, by as isize + dy);
                    if x < 0 || y < 0 || x >= grid.gw as isize || y >= grid.gh as isize {
                        continue;
                    }
                    let j = y as usize * grid.gw + x as usize;
                    if confidence[j] > 0 {
                        neighbors.push(vectors[j]);
                    }
                }
            }
            let best = neighbors
                .iter()
                .min_by_key(|a| {
                    neighbors
                        .iter()
                        .map(|b| (a[0] - b[0]).abs() + (a[1] - b[1]).abs())
                        .sum::<i32>()
                })
                .copied()
                .unwrap_or(vectors[i]);
            out[i] = best;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testscene::{textured, Scene};

    fn eye<'a>(prev: &'a Plane, cur: &'a Plane) -> EyeInput<'a> {
        EyeInput {
            previous: prev.view(),
            current: cur.view(),
            intrinsics: EyeIntrinsics::symmetric(1.0, cur.width(), cur.height()),
        }
    }

    fn interior_vectors(field: &MotionField, eye: usize) -> Vec<[f32; 2]> {
        let s = field.shape();
        let mut out = Vec::new();
        for by in 1..usize::from(s.grid_h()) - 1 {
            for bx in 1..usize::from(s.grid_w()) - 1 {
                out.push(field.effective_px(eye, bx, by));
            }
        }
        out
    }

    #[test]
    fn uniform_translation_is_recovered_with_sub_pixel_precision() {
        for (scan, shift) in [Scan::Sequential, Scan::Parallel]
            .into_iter()
            .flat_map(|scan| [[6.0, 0.0], [-3.5, 2.5], [10.0, -7.0]].map(|s| (scan, s)))
        {
            let config = EstimatorConfig {
                scan,
                ..EstimatorConfig::default()
            };
            let prev = textured(96, 80, [0.0, 0.0], 11);
            let cur = textured(96, 80, shift, 11);
            let est = estimate(
                &[eye(&prev, &cur)],
                Quat::IDENTITY,
                Quat::IDENTITY,
                &config,
                None,
            )
            .unwrap();
            assert!(!est.scene_cut);
            // Encoded pixels = 2 × input pixels.
            let want = [shift[0] * 2.0, shift[1] * 2.0];
            let vs = interior_vectors(&est.field, 0);
            let good = vs
                .iter()
                .filter(|v| (v[0] - want[0]).abs() <= 0.5 && (v[1] - want[1]).abs() <= 0.5)
                .count();
            assert!(
                good * 10 >= vs.len() * 9,
                "{scan:?} shift {shift:?}: {good}/{} ({vs:?})",
                vs.len()
            );
        }
    }

    #[test]
    fn moving_object_over_static_background() {
        for scan in [Scan::Sequential, Scan::Parallel] {
            moving_object_over_static_background_with(scan);
        }
    }

    fn moving_object_over_static_background_with(scan: Scan) {
        let scene = Scene::object_over_background(128, 96);
        let prev = scene.render(0.0);
        let cur = scene.render(1.0);
        let config = EstimatorConfig {
            scan,
            ..EstimatorConfig::default()
        };
        let est = estimate(
            &[eye(&prev, &cur)],
            Quat::IDENTITY,
            Quat::IDENTITY,
            &config,
            None,
        )
        .unwrap();
        let field = &est.field;
        let s = field.shape();
        let block_in = 8.0; // 16 encoded px / plane_scale 2
        let mut object_ok = 0;
        let mut object_n = 0;
        let mut background_ok = 0;
        let mut background_n = 0;
        for by in 1..usize::from(s.grid_h()) - 1 {
            for bx in 1..usize::from(s.grid_w()) - 1 {
                let (x0, y0) = (bx as f32 * block_in, by as f32 * block_in);
                let v = field.effective_px(0, bx, by);
                match scene.block_class(x0, y0, block_in, 1.0) {
                    Some(true) => {
                        object_n += 1;
                        let want = [scene.velocity[0] * 2.0, scene.velocity[1] * 2.0];
                        if (v[0] - want[0]).abs() <= 1.0 && (v[1] - want[1]).abs() <= 1.0 {
                            object_ok += 1;
                        }
                    }
                    Some(false) => {
                        background_n += 1;
                        if v[0].abs() <= 0.5 && v[1].abs() <= 0.5 {
                            background_ok += 1;
                        }
                    }
                    None => {}
                }
            }
        }
        assert!(
            object_n >= 4 && object_ok * 10 >= object_n * 8,
            "{scan:?} object {object_ok}/{object_n}"
        );
        assert!(
            background_ok * 20 >= background_n * 19,
            "{scan:?} background {background_ok}/{background_n}"
        );
    }

    #[test]
    fn pure_head_rotation_is_compensated_to_zero_motion() {
        let (w, h) = (96, 80);
        let k = EyeIntrinsics::symmetric(1.0, w, h);
        let q0 = Quat::IDENTITY;
        let q1 = Quat::from_axis_angle([0.0, 1.0, 0.0], 0.06)
            * Quat::from_axis_angle([1.0, 0.0, 0.0], -0.03);
        let prev = crate::testscene::environment(k, q0);
        let cur = crate::testscene::environment(k, q1);
        let config = EstimatorConfig::default();
        let est = estimate(
            &[EyeInput {
                previous: prev.view(),
                current: cur.view(),
                intrinsics: k,
            }],
            q0,
            q1,
            &config,
            None,
        )
        .unwrap();
        let vs = interior_vectors(&est.field, 0);
        let still = vs
            .iter()
            .filter(|v| v[0].abs() <= 1.0 && v[1].abs() <= 1.0)
            .count();
        assert!(still * 10 >= vs.len() * 9, "{still}/{} {vs:?}", vs.len());
        // Without compensation the same pair shows large motion.
        let raw = estimate(
            &[EyeInput {
                previous: prev.view(),
                current: cur.view(),
                intrinsics: k,
            }],
            q0,
            q0,
            &config,
            None,
        )
        .unwrap();
        let moving = interior_vectors(&raw.field, 0)
            .iter()
            .filter(|v| v[0].abs() > 2.0)
            .count();
        assert!(moving * 2 > vs.len(), "{moving}/{}", vs.len());
    }

    #[test]
    fn unrelated_frames_are_a_scene_cut() {
        let prev = textured(96, 80, [0.0, 0.0], 3);
        let cur = Plane::from_fn(
            96,
            80,
            |x, y| if (x / 3 + y / 5) % 2 == 0 { 250 } else { 5 },
        )
        .unwrap();
        let est = estimate(
            &[eye(&prev, &cur)],
            Quat::IDENTITY,
            Quat::IDENTITY,
            &EstimatorConfig::default(),
            None,
        )
        .unwrap();
        assert!(est.scene_cut, "residual {}", est.mean_residual);
        let dark = Plane::filled(96, 80, 0).unwrap();
        let bright = Plane::filled(96, 80, 200).unwrap();
        let fade = estimate(
            &[eye(&dark, &bright)],
            Quat::IDENTITY,
            Quat::IDENTITY,
            &EstimatorConfig::default(),
            None,
        )
        .unwrap();
        assert!(fade.scene_cut);
    }

    #[test]
    fn unrelated_textures_are_a_cut_relative_to_their_contrast() {
        // Two unrelated textures of the same statistics: block matching still
        // finds partial matches (residual ~20, below the absolute 30), but far
        // above what a real match leaves relative to the block texture.
        let prev = textured(96, 80, [0.0, 0.0], 3);
        let cut = textured(96, 80, [0.0, 0.0], 555);
        let config = EstimatorConfig::default();
        let est = estimate(
            &[eye(&prev, &cut)],
            Quat::IDENTITY,
            Quat::IDENTITY,
            &config,
            None,
        )
        .unwrap();
        assert!(est.mean_residual < config.scene_cut_residual);
        assert!(
            est.scene_cut,
            "residual {} texture {}",
            est.mean_residual, est.mean_texture
        );
        let moved = textured(96, 80, [3.0, 1.0], 3);
        let est = estimate(
            &[eye(&prev, &moved)],
            Quat::IDENTITY,
            Quat::IDENTITY,
            &config,
            None,
        )
        .unwrap();
        assert!(
            !est.scene_cut && est.mean_residual < 0.1 * est.mean_texture,
            "residual {} texture {}",
            est.mean_residual,
            est.mean_texture
        );
    }

    #[test]
    fn two_eyes_temporal_candidate_and_input_validation() {
        let prev = textured(64, 64, [0.0, 0.0], 5);
        let cur = textured(64, 64, [4.0, 0.0], 5);
        let config = EstimatorConfig::default();
        let first = estimate(
            &[eye(&prev, &cur), eye(&prev, &cur)],
            Quat::IDENTITY,
            Quat::IDENTITY,
            &config,
            None,
        )
        .unwrap();
        assert_eq!(first.field.shape().eyes(), 2);
        assert_eq!(
            interior_vectors(&first.field, 0),
            interior_vectors(&first.field, 1)
        );
        let second = estimate(
            &[eye(&prev, &cur), eye(&prev, &cur)],
            Quat::IDENTITY,
            Quat::IDENTITY,
            &config,
            Some(&first.field),
        )
        .unwrap();
        // The temporal candidate can only keep or improve a converged field.
        for (a, b) in interior_vectors(&second.field, 0)
            .iter()
            .zip(interior_vectors(&first.field, 0))
        {
            assert!(
                (a[0] - b[0]).abs() <= 0.5 && (a[1] - b[1]).abs() <= 0.5,
                "{a:?} vs {b:?}"
            );
        }
        let small = textured(32, 32, [0.0, 0.0], 5);
        assert_eq!(
            estimate(
                &[eye(&small, &cur)],
                Quat::IDENTITY,
                Quat::IDENTITY,
                &config,
                None
            )
            .unwrap_err(),
            EstimateError::SizeMismatch
        );
        assert_eq!(
            estimate(&[], Quat::IDENTITY, Quat::IDENTITY, &config, None).unwrap_err(),
            EstimateError::Eyes
        );
        let bad = EstimatorConfig {
            levels: 0,
            ..config
        };
        assert_eq!(
            estimate(
                &[eye(&prev, &cur)],
                Quat::IDENTITY,
                Quat::IDENTITY,
                &bad,
                None
            )
            .unwrap_err(),
            EstimateError::Config
        );
    }
}
