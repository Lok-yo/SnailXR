//! The experiment: play a full-rate sequence as if the game only produced
//! some frames, rebuild each missing one like the headset would, and score it
//! against the real frame.
//!
//! For every missing frame `k` with real frames `previous < current < k`:
//!
//! - **repeat**: show `current` unchanged (no reprojection at all);
//! - **ATW**: `current` re-projected from its render orientation to the one of
//!   `k` (what the runtime does today with a repeated frame);
//! - **SSW**: the PC field `previous → current` goes through the wire codec
//!   and the bitrate budget, `current` is mesh-warped by `r` intervals and the
//!   result gets the same ATW. When the headset would not synthesize (scene
//!   cut, no field, `r` out of range) SSW equals ATW, as on the headset.
//!
//! All three are scored over the same mask: pixels ATW can fill, minus a
//! border margin.

use std::fmt;
use std::path::PathBuf;
use std::time::Instant;

use snail_ssw::{
    budget_bytes_per_field, decode_payload, encode_payload, estimate, extrapolation_ratio,
    mesh_warp, prewarp_rotation, Encoding, Estimate, EstimatorConfig, EyeInput, MotionField, Plane,
    PlaneRef,
};

use crate::metrics::{masked_psnr, masked_ssim, quantile};
use crate::recording::write_pgm;
use crate::sequence::{FrameMeta, LabError, Sequence};

/// Largest payload the RFC lets a field use (48 chunks of 1 352 bytes).
pub const MAX_FIELD_PAYLOAD: usize = 48 * 1_352;
/// Default of setting 16 (SSW motion budget), kbps.
pub const DEFAULT_BUDGET_KBPS: u32 = 2_000;
/// Per-frame ΔPSNR (SSW − ATW) below which a frame counts as made worse.
pub const WORSE_DB: f64 = -0.5;

/// Which frames the game produces.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Cadence {
    /// `locked_half`: even frames are real, odd ones are synthesized (`r ≈ 0.5`).
    Half,
    /// `auto` covering late frames: the last frame of every group of `n` is
    /// missing and extrapolated a whole interval (`r ≈ 1`).
    Drop(usize),
}

impl Cadence {
    /// Whether full-rate frame `index` comes from the game.
    pub const fn is_real(self, index: usize) -> bool {
        match self {
            Self::Half => index.is_multiple_of(2),
            Self::Drop(n) => index % n != n - 1,
        }
    }
}

impl fmt::Display for Cadence {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Half => f.write_str("half"),
            Self::Drop(n) => write!(f, "drop:{n}"),
        }
    }
}

/// Lab configuration.
#[derive(Clone, Debug)]
pub struct LabConfig {
    /// Estimator tunables (`plane_scale` is taken from the sequence).
    pub estimator: EstimatorConfig,
    /// Which frames are dropped.
    pub cadence: Cadence,
    /// Setting 16, kbps.
    pub budget_kbps: u32,
    /// Feed the previous field to the estimator as temporal candidate.
    pub temporal: bool,
    /// Border excluded from the scores, in stored pixels.
    pub margin: usize,
    /// Write `truth | ATW | SSW | error×4` images of eye 0 here.
    pub dump: Option<PathBuf>,
    /// Dump one synthesized frame out of this many.
    pub dump_every: usize,
}

impl Default for LabConfig {
    fn default() -> Self {
        Self {
            estimator: EstimatorConfig::default(),
            cadence: Cadence::Half,
            budget_kbps: DEFAULT_BUDGET_KBPS,
            temporal: true,
            margin: 4,
            dump: None,
            dump_every: 8,
        }
    }
}

/// What the headset would have done with a missing frame.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Outcome {
    /// Synthesized; `coarsened` halvings were needed to fit the budget.
    Synthesized {
        /// 0 = sent at the estimator's block size.
        coarsened: u8,
    },
    /// The estimator flagged a scene cut: repeat with ATW.
    SceneCut,
    /// The field did not fit the bitrate budget even at block 32: no field.
    OverBudget,
    /// Configuration or reference space changed between the two frames.
    NoField,
    /// `r` outside `(0, 1]`.
    Ratio,
}

impl Outcome {
    /// Short label for tables and CSV.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Synthesized { .. } => "synth",
            Self::SceneCut => "scene_cut",
            Self::OverBudget => "over_budget",
            Self::NoField => "no_field",
            Self::Ratio => "ratio",
        }
    }
}

/// PSNR (dB) and SSIM of one method on one frame (mean over eyes).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Score {
    /// dB, capped at [`crate::metrics::PSNR_CAP`].
    pub psnr: f64,
    /// 0..1.
    pub ssim: f64,
}

/// Result for one missing frame.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FrameResult {
    /// Full-rate index of the missing frame.
    pub index: usize,
    /// Real frame it was rebuilt from.
    pub current: usize,
    /// Extrapolation ratio `r`.
    pub ratio: f32,
    /// Headset decision.
    pub outcome: Outcome,
    /// Repeat without reprojection.
    pub repeat: Score,
    /// Rotation-only reprojection.
    pub atw: Score,
    /// Synthesized frame (equals `atw` when not synthesized).
    pub ssw: Score,
    /// Encoded field bytes on the wire (0 without field).
    pub field_bytes: usize,
    /// Fraction of blocks with nonzero confidence.
    pub confident: f32,
    /// Mean motion-compensated residual of the field (scene-cut diagnostics).
    pub residual: f32,
    /// CPU time of the reference estimator for this field, ms.
    pub estimate_ms: f64,
    /// CPU time of the reference mesh warp (all eyes), ms.
    pub warp_ms: f64,
}

/// Aggregates of one run.
#[derive(Clone, Debug, PartialEq)]
pub struct Summary {
    /// Sequence name.
    pub name: String,
    /// Missing frames scored.
    pub frames: usize,
    /// Frames actually synthesized.
    pub synthesized: usize,
    /// Fallbacks by reason.
    pub scene_cuts: usize,
    /// Fields over the bitrate budget.
    pub over_budget: usize,
    /// Missing frames with no usable field (config/space change).
    pub no_field: usize,
    /// Missing frames with `r` out of range.
    pub ratio_skips: usize,
    /// Synthesized frames whose field had to be coarsened.
    pub coarsened: usize,
    /// Mean scores: repeat, ATW, SSW.
    pub repeat: Score,
    /// See [`Summary::repeat`].
    pub atw: Score,
    /// See [`Summary::repeat`].
    pub ssw: Score,
    /// 5th percentile of per-frame PSNR(SSW) − PSNR(ATW).
    pub delta_p5: f64,
    /// Frames where SSW lost more than [`WORSE_DB`] against ATW.
    pub worse_frames: usize,
    /// Field size percentiles (synthesized frames).
    pub bytes_p50: usize,
    /// See [`Summary::bytes_p50`].
    pub bytes_p95: usize,
    /// Mean confident fraction (synthesized frames).
    pub confident: f32,
    /// Mean estimator CPU time per field, ms.
    pub estimate_ms: f64,
    /// Mean warp CPU time per synthesized frame, ms.
    pub warp_ms: f64,
}

impl Summary {
    /// Mean PSNR(SSW) − PSNR(ATW).
    pub fn delta_psnr(&self) -> f64 {
        self.ssw.psnr - self.atw.psnr
    }
}

struct Field {
    /// Pair it describes.
    previous: usize,
    current: usize,
    estimate: Estimate,
    estimate_ms: f64,
}

enum Sent {
    Field(MotionField, usize, u8),
    SceneCut,
    OverBudget,
}

/// Fits a field into `budget` bytes: encoding 1, then block 32, else nothing.
pub fn fit_budget(field: &MotionField, budget: usize) -> Option<(MotionField, Vec<u8>, u8)> {
    let budget = budget.min(MAX_FIELD_PAYLOAD);
    let mut current = field.clone();
    let mut halvings = 0;
    loop {
        let wire = encode_payload(&current, Encoding::DeltaZeroRun);
        if wire.len() <= budget {
            return Some((current, wire, halvings));
        }
        current = current.coarsen()?;
        halvings += 1;
    }
}

/// Runs the lab over one sequence.
pub fn run_sequence(
    sequence: &dyn Sequence,
    config: &LabConfig,
) -> Result<Vec<FrameResult>, LabError> {
    let frames = sequence.frames();
    let eyes = sequence.eyes();
    let mut estimator = config.estimator;
    estimator.plane_scale = sequence.plane_scale();
    let ppe = 1.0 / f32::from(sequence.plane_scale());

    if let Some(dir) = &config.dump {
        std::fs::create_dir_all(dir).map_err(|e| LabError::Io(dir.clone(), e))?;
    }

    let mut cache: Vec<(usize, std::rc::Rc<Vec<Plane>>)> = Vec::new();
    let mut load = |index: usize| -> Result<std::rc::Rc<Vec<Plane>>, LabError> {
        if let Some((_, planes)) = cache.iter().find(|(i, _)| *i == index) {
            return Ok(planes.clone());
        }
        let planes = std::rc::Rc::new(sequence.load(index)?);
        if planes.len() != eyes.len()
            || planes
                .iter()
                .any(|p| (p.width(), p.height()) != (eyes[0].width, eyes[0].height))
        {
            return Err(LabError::Format(format!(
                "frame {index} has the wrong size"
            )));
        }
        if cache.len() >= 4 {
            cache.remove(0);
        }
        cache.push((index, planes.clone()));
        Ok(planes)
    };

    let mut reals: Vec<usize> = Vec::new();
    let mut field: Option<Field> = None;
    let mut results = Vec::new();
    let mut synthesized = 0usize;

    for index in 0..frames.len() {
        if config.cadence.is_real(index) {
            // The PC estimates a field for every new real frame.
            if let Some(&previous) = reals.last() {
                field = estimate_pair(
                    sequence,
                    &mut load,
                    &estimator,
                    config,
                    previous,
                    index,
                    field.take(),
                )?;
            }
            reals.push(index);
            continue;
        }
        let (Some(&current), Some(&previous)) = (reals.last(), reals.iter().rev().nth(1)) else {
            continue; // warm-up: nothing presented or no field possible yet
        };
        let truth_meta = frames[index];
        let (cur_meta, prev_meta) = (frames[current], frames[previous]);
        let interval = cur_meta.render_ns - prev_meta.render_ns;
        let ratio = u32::try_from(interval)
            .ok()
            .and_then(|i| extrapolation_ratio(truth_meta.render_ns, cur_meta.render_ns, i));

        let usable = field.as_ref().filter(|f| {
            f.previous == previous && f.current == current && same_space(&prev_meta, &cur_meta)
        });
        let residual = usable.map_or(f32::NAN, |f| f.estimate.mean_residual);
        let (outcome, sent, estimate_ms) = match (usable, ratio) {
            (None, _) => (Outcome::NoField, None, 0.0),
            (Some(f), _) if f.estimate.scene_cut => (Outcome::SceneCut, None, f.estimate_ms),
            (Some(f), None) => (Outcome::Ratio, None, f.estimate_ms),
            (Some(f), Some(_)) => {
                let budget = budget_bytes_per_field(config.budget_kbps, interval as u32);
                match send(&f.estimate, budget) {
                    Sent::Field(field, bytes, coarsened) => (
                        Outcome::Synthesized { coarsened },
                        Some((field, bytes)),
                        f.estimate_ms,
                    ),
                    Sent::SceneCut => (Outcome::SceneCut, None, f.estimate_ms),
                    Sent::OverBudget => (Outcome::OverBudget, None, f.estimate_ms),
                }
            }
        };

        let current_planes = load(current)?;
        let truth_planes = load(index)?;
        let mut scores = [[Score::default(); 3]; 2];
        let mut warp_ms = 0.0;
        let dump_this = config.dump.is_some()
            && sent.is_some()
            && synthesized.is_multiple_of(config.dump_every.max(1));
        for (eye, k) in eyes.iter().enumerate() {
            let cur = current_planes[eye].view();
            let truth = truth_planes[eye].view();
            let (atw, valid) =
                prewarp_rotation(cur, *k, cur_meta.orientation, truth_meta.orientation);
            let ssw = match (&sent, ratio) {
                (Some((field, _)), Some(r)) => {
                    let start = Instant::now();
                    let warped = mesh_warp(cur, field, eye, ppe, r);
                    warp_ms += start.elapsed().as_secs_f64() * 1e3;
                    prewarp_rotation(
                        warped.view(),
                        *k,
                        cur_meta.orientation,
                        truth_meta.orientation,
                    )
                    .0
                }
                _ => atw.clone(),
            };
            let score = |img: PlaneRef<'_>| -> Score {
                Score {
                    psnr: masked_psnr(img, truth, &valid, config.margin).unwrap_or(f64::NAN),
                    ssim: masked_ssim(img, truth, &valid, config.margin).unwrap_or(f64::NAN),
                }
            };
            let s = [score(cur), score(atw.view()), score(ssw.view())];
            scores[eye] = s;
            if dump_this && eye == 0 {
                if let Some(dir) = &config.dump {
                    dump_frame(dir, sequence.name(), index, truth, atw.view(), ssw.view())?;
                }
            }
        }
        if sent.is_some() {
            synthesized += 1;
        }
        let mean = |m: usize| {
            let n = eyes.len() as f64;
            Score {
                psnr: scores[..eyes.len()].iter().map(|s| s[m].psnr).sum::<f64>() / n,
                ssim: scores[..eyes.len()].iter().map(|s| s[m].ssim).sum::<f64>() / n,
            }
        };
        results.push(FrameResult {
            index,
            current,
            ratio: ratio.unwrap_or(f32::NAN),
            outcome,
            repeat: mean(0),
            atw: mean(1),
            ssw: mean(2),
            field_bytes: sent.as_ref().map_or(0, |(_, b)| *b),
            confident: sent.as_ref().map_or(0.0, |(f, _)| f.confident_fraction()),
            residual,
            estimate_ms,
            warp_ms,
        });
    }
    Ok(results)
}

fn same_space(a: &FrameMeta, b: &FrameMeta) -> bool {
    a.config_revision == b.config_revision
        && a.reference_space_generation == b.reference_space_generation
}

fn estimate_pair(
    sequence: &dyn Sequence,
    load: &mut impl FnMut(usize) -> Result<std::rc::Rc<Vec<Plane>>, LabError>,
    estimator: &EstimatorConfig,
    config: &LabConfig,
    previous: usize,
    current: usize,
    last: Option<Field>,
) -> Result<Option<Field>, LabError> {
    let frames = sequence.frames();
    if !same_space(&frames[previous], &frames[current]) {
        return Ok(None);
    }
    let prev_planes = load(previous)?;
    let cur_planes = load(current)?;
    let inputs: Vec<EyeInput<'_>> = sequence
        .eyes()
        .iter()
        .enumerate()
        .map(|(eye, &k)| EyeInput {
            previous: prev_planes[eye].view(),
            current: cur_planes[eye].view(),
            intrinsics: k,
        })
        .collect();
    // The previous field is a valid temporal candidate only if it ends where
    // this one starts and was not a cut.
    let temporal = last
        .as_ref()
        .filter(|f| config.temporal && f.current == previous && !f.estimate.scene_cut)
        .map(|f| &f.estimate.field);
    let start = Instant::now();
    let result = estimate(
        &inputs,
        frames[previous].orientation,
        frames[current].orientation,
        estimator,
        temporal,
    )
    .map_err(|e| LabError::Usage(format!("estimator: {e:?}")))?;
    Ok(Some(Field {
        previous,
        current,
        estimate: result,
        estimate_ms: start.elapsed().as_secs_f64() * 1e3,
    }))
}

fn send(estimate: &Estimate, budget: usize) -> Sent {
    if estimate.scene_cut {
        return Sent::SceneCut;
    }
    let Some((field, wire, coarsened)) = fit_budget(&estimate.field, budget) else {
        return Sent::OverBudget;
    };
    // What the headset decodes, not what the PC holds.
    let received =
        decode_payload(field.shape(), Encoding::DeltaZeroRun, &wire).expect("codec round trip");
    debug_assert_eq!(received, field);
    Sent::Field(received, wire.len(), coarsened)
}

fn dump_frame(
    dir: &std::path::Path,
    name: &str,
    index: usize,
    truth: PlaneRef<'_>,
    atw: PlaneRef<'_>,
    ssw: PlaneRef<'_>,
) -> Result<(), LabError> {
    let (w, h) = (truth.width(), truth.height());
    let mut data = vec![0u8; 4 * w * h];
    for y in 0..h {
        for x in 0..w {
            let row = y * 4 * w;
            data[row + x] = truth.at(x, y);
            data[row + w + x] = atw.at(x, y);
            data[row + 2 * w + x] = ssw.at(x, y);
            data[row + 3 * w + x] =
                (u16::from(ssw.at(x, y).abs_diff(truth.at(x, y))) * 4).min(255) as u8;
        }
    }
    write_pgm(&dir.join(format!("{name}-{index:05}.pgm")), 4 * w, h, &data)
}

/// Aggregates per-frame results.
pub fn summarize(name: &str, results: &[FrameResult]) -> Summary {
    let synth: Vec<&FrameResult> = results
        .iter()
        .filter(|r| matches!(r.outcome, Outcome::Synthesized { .. }))
        .collect();
    let count = |o: Outcome| results.iter().filter(|r| r.outcome == o).count();
    let mean_score = |f: fn(&FrameResult) -> Score| {
        let valid: Vec<Score> = results
            .iter()
            .map(f)
            .filter(|s| s.psnr.is_finite() && s.ssim.is_finite())
            .collect();
        let n = valid.len().max(1) as f64;
        Score {
            psnr: valid.iter().map(|s| s.psnr).sum::<f64>() / n,
            ssim: valid.iter().map(|s| s.ssim).sum::<f64>() / n,
        }
    };
    let deltas: Vec<f64> = results
        .iter()
        .map(|r| r.ssw.psnr - r.atw.psnr)
        .filter(|d| d.is_finite())
        .collect();
    let bytes: Vec<f64> = synth.iter().map(|r| r.field_bytes as f64).collect();
    let estimates: Vec<f64> = results
        .iter()
        .map(|r| r.estimate_ms)
        .filter(|&ms| ms > 0.0)
        .collect();
    let mean = |v: &[f64]| v.iter().sum::<f64>() / v.len().max(1) as f64;
    Summary {
        name: name.to_owned(),
        frames: results.len(),
        synthesized: synth.len(),
        scene_cuts: count(Outcome::SceneCut),
        over_budget: count(Outcome::OverBudget),
        no_field: count(Outcome::NoField),
        ratio_skips: count(Outcome::Ratio),
        coarsened: synth
            .iter()
            .filter(|r| r.outcome != Outcome::Synthesized { coarsened: 0 })
            .count(),
        repeat: mean_score(|r| r.repeat),
        atw: mean_score(|r| r.atw),
        ssw: mean_score(|r| r.ssw),
        delta_p5: quantile(&deltas, 0.05).unwrap_or(0.0),
        worse_frames: deltas.iter().filter(|&&d| d < WORSE_DB).count(),
        bytes_p50: quantile(&bytes, 0.5).unwrap_or(0.0) as usize,
        bytes_p95: quantile(&bytes, 0.95).unwrap_or(0.0) as usize,
        confident: synth.iter().map(|r| r.confident).sum::<f32>() / synth.len().max(1) as f32,
        estimate_ms: mean(&estimates),
        warp_ms: mean(&synth.iter().map(|r| r.warp_ms).collect::<Vec<_>>()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use snail_ssw::{FieldShape, MotionField};

    #[test]
    fn cadences_pick_the_real_frames() {
        let real = |c: Cadence| (0..8).filter(|&i| c.is_real(i)).collect::<Vec<_>>();
        assert_eq!(real(Cadence::Half), [0, 2, 4, 6]);
        assert_eq!(real(Cadence::Drop(4)), [0, 1, 2, 4, 5, 6]);
    }

    #[test]
    fn budget_fit_coarsens_until_block_32() {
        let shape = FieldShape::new(1, 20, 20, 8, 2).unwrap();
        let mut field = MotionField::zeroed(shape);
        for i in 0..400 {
            let v = [(i * 37 % 41) as i8 - 20, (i * 11 % 23) as i8 - 11];
            field.set(0, i % 20, i / 20, v, 3);
        }
        let full = encode_payload(&field, Encoding::DeltaZeroRun).len();
        let (fit, wire, halvings) = fit_budget(&field, full).unwrap();
        assert_eq!((halvings, wire.len()), (0, full));
        assert_eq!(fit, field);
        let (fit, _, halvings) = fit_budget(&field, full / 3).unwrap();
        assert!(halvings >= 1 && fit.shape().block_px() > 8);
        assert!(fit_budget(&field, 4).is_none());
    }
}
