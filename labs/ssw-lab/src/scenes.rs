//! Built-in synthetic sequences: textured sprites moving over a textured
//! panorama while the head turns. Everything lives in **world angles**
//! (yaw/pitch), so head rotation alone is exactly what ATW compensates and
//! only sprite motion is left for SSW. Distances are given in "world pixels":
//! radians times the pixels per tangent unit of the eye at the image center.

use snail_ssw::testscene::Texture;
use snail_ssw::{EyeIntrinsics, Plane, Quat};

use crate::sequence::{FrameMeta, LabError, Sequence};

/// Nominal full-rate interval of synthetic sequences (72 Hz).
pub const FRAME_NS: u64 = 13_888_889;

/// A textured rectangle moving in world angles.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Sprite {
    /// Texture seed.
    pub seed: u64,
    /// Center at frame 0, world px from straight ahead (+x right, +y down).
    pub center: [f32; 2],
    /// Size in world px.
    pub size: [f32; 2],
    /// Velocity in world px per full-rate frame.
    pub velocity: [f32; 2],
    /// Optional circular motion `(radius px, period frames)` added on top.
    pub orbit: Option<(f32, f32)>,
    /// Bounce the linear motion between `±range` px (per axis) so fast
    /// objects stay on screen.
    pub bounce: Option<f32>,
}

/// Folds `x` into `[-range, range]` like a ball bouncing between two walls.
fn fold(x: f32, range: f32) -> f32 {
    let p = (x + range).rem_euclid(4.0 * range);
    if p < 2.0 * range {
        p - range
    } else {
        3.0 * range - p
    }
}

impl Sprite {
    fn center_at(&self, t: f32) -> [f32; 2] {
        let mut c = [
            self.center[0] + self.velocity[0] * t,
            self.center[1] + self.velocity[1] * t,
        ];
        if let Some(range) = self.bounce {
            c = c.map(|v| fold(v, range));
        }
        if let Some((radius, period)) = self.orbit {
            let a = std::f32::consts::TAU * t / period;
            c[0] += radius * a.cos();
            c[1] += radius * a.sin();
        }
        c
    }
}

/// Description of a synthetic sequence.
#[derive(Clone, Debug, PartialEq)]
pub struct SceneSpec {
    /// Name used on the command line.
    pub name: &'static str,
    /// One-line description.
    pub about: &'static str,
    /// Sprites, drawn in order (later ones on top).
    pub sprites: Vec<Sprite>,
    /// Head yaw and pitch rate in degrees per full-rate frame.
    pub head_rate_deg: [f32; 2],
    /// Frame from which the panorama and sprites change completely.
    pub cut_at: Option<usize>,
}

fn sprite(seed: u64, center: [f32; 2], size: [f32; 2], velocity: [f32; 2]) -> Sprite {
    Sprite {
        seed,
        center,
        size,
        velocity,
        orbit: None,
        bounce: None,
    }
}

/// Every built-in scene, scaled for an eye `width` pixels wide.
pub fn catalog(width: usize, frames: usize) -> Vec<SceneSpec> {
    // Sizes and speeds scale with the eye so `--size` keeps the same motion
    // in degrees; the defaults are written for a 192-px-wide ½-res eye.
    let s = width as f32 / 192.0;
    let v = |x: f32, y: f32| [x * s, y * s];
    vec![
        SceneSpec {
            name: "static",
            about: "nothing moves: SSW must equal repeating the frame",
            sprites: vec![sprite(99, v(-10.0, 0.0), v(60.0, 50.0), [0.0, 0.0])],
            head_rate_deg: [0.0, 0.0],
            cut_at: None,
        },
        SceneSpec {
            name: "yaw",
            about: "head turning 36°/s, static world: SSW must equal ATW",
            sprites: vec![sprite(99, v(-10.0, 0.0), v(60.0, 50.0), [0.0, 0.0])],
            head_rate_deg: [0.5, 0.15],
            cut_at: None,
        },
        SceneSpec {
            name: "object",
            about: "static head, one object moving 2 px/frame",
            sprites: vec![sprite(99, v(-40.0, -10.0), v(64.0, 56.0), v(2.0, 0.5))],
            head_rate_deg: [0.0, 0.0],
            cut_at: None,
        },
        SceneSpec {
            name: "yaw-object",
            about: "head turning right: background slides left, an object slides right",
            sprites: vec![sprite(99, v(-10.0, 0.0), v(64.0, 56.0), v(1.8, 0.4))],
            head_rate_deg: [0.5, 0.0],
            cut_at: None,
        },
        SceneSpec {
            name: "crossing",
            about: "two objects crossing: occlusion and disocclusion",
            sprites: vec![
                sprite(99, v(-45.0, -8.0), v(52.0, 52.0), v(2.5, 0.0)),
                sprite(123, v(45.0, 8.0), v(44.0, 60.0), v(-2.5, -0.3)),
            ],
            head_rate_deg: [0.0, 0.0],
            cut_at: None,
        },
        SceneSpec {
            name: "orbit",
            about: "object on a circle: curved motion, linear extrapolation error",
            sprites: vec![Sprite {
                orbit: Some((28.0 * s, 48.0)),
                ..sprite(99, [0.0, 0.0], v(48.0, 48.0), [0.0, 0.0])
            }],
            head_rate_deg: [0.0, 0.0],
            cut_at: None,
        },
        SceneSpec {
            name: "fast",
            about: "object bouncing at 6 px/frame (12 px per half-rate interval)",
            sprites: vec![Sprite {
                bounce: Some(60.0 * s),
                ..sprite(99, v(-50.0, 0.0), v(56.0, 56.0), v(6.0, 0.0))
            }],
            head_rate_deg: [0.0, 0.0],
            cut_at: None,
        },
        SceneSpec {
            name: "cut",
            about: "moving object, then a scene cut halfway: SSW must fall back",
            sprites: vec![sprite(99, v(-40.0, -10.0), v(64.0, 56.0), v(2.0, 0.5))],
            head_rate_deg: [0.2, 0.0],
            cut_at: Some(frames / 2),
        },
    ]
}

/// Quest-like asymmetric FOV (tangents) of one eye at `width × height`.
pub fn default_eye(eye: usize, width: usize, height: usize) -> EyeIntrinsics {
    let (inner, outer) = (0.85, 1.0);
    let (tan_left, tan_right) = if eye == 0 {
        (-outer, inner)
    } else {
        (-inner, outer)
    };
    EyeIntrinsics {
        tan_left,
        tan_right,
        tan_up: 0.95,
        tan_down: -1.1,
        width,
        height,
    }
}

/// A [`SceneSpec`] rendered on demand.
#[derive(Clone, Debug)]
pub struct SyntheticSequence {
    spec: SceneSpec,
    eyes: Vec<EyeIntrinsics>,
    frames: Vec<FrameMeta>,
    panorama: [Texture; 2],
    textures: Vec<[Texture; 2]>,
}

impl SyntheticSequence {
    /// Sequence of `frames` full-rate frames with `eyes` (1 or 2) eyes of
    /// `width × height` stored pixels (½-res luma: `plane_scale` 2).
    pub fn new(
        spec: SceneSpec,
        eyes: usize,
        width: usize,
        height: usize,
        frames: usize,
    ) -> Result<Self, LabError> {
        if !(1..=2).contains(&eyes) || width < 16 || height < 16 || frames < 3 {
            return Err(LabError::Usage(
                "synthetic scenes need 1–2 eyes, at least 16×16 px and 3 frames".into(),
            ));
        }
        let eye_list = (0..eyes).map(|e| default_eye(e, width, height)).collect();
        let [yaw, pitch] = spec.head_rate_deg.map(f32::to_radians);
        let frame_meta = (0..frames)
            .map(|i| {
                let t = i as f32;
                let q = Quat::from_axis_angle([0.0, 1.0, 0.0], -yaw * t)
                    * Quat::from_axis_angle([1.0, 0.0, 0.0], pitch * t);
                FrameMeta {
                    frame_id: i as u64 + 1,
                    render_ns: 1_000_000_000 + i as u64 * FRAME_NS,
                    config_revision: 1,
                    reference_space_generation: 1,
                    position: [0.0; 3],
                    orientation: q,
                }
            })
            .collect();
        let textures = spec
            .sprites
            .iter()
            .map(|s| [Texture::new(s.seed), Texture::new(s.seed + 1_000)])
            .collect();
        Ok(Self {
            spec,
            eyes: eye_list,
            frames: frame_meta,
            panorama: [Texture::new(21), Texture::new(555)],
            textures,
        })
    }

    /// The scene description.
    pub const fn spec(&self) -> &SceneSpec {
        &self.spec
    }

    fn render_eye(&self, k: EyeIntrinsics, index: usize) -> Plane {
        let q = self.frames[index].orientation;
        let t = index as f32;
        let world = usize::from(self.spec.cut_at.is_some_and(|c| index >= c));
        // World px per radian: pixels per tangent unit at the image center.
        let ppr = k.width as f32 / (k.tan_right - k.tan_left);
        let rects: Vec<[f32; 4]> = self
            .spec
            .sprites
            .iter()
            .map(|s| {
                let c = s.center_at(t);
                [
                    c[0] - s.size[0] / 2.0,
                    c[1] - s.size[1] / 2.0,
                    c[0] + s.size[0] / 2.0,
                    c[1] + s.size[1] / 2.0,
                ]
            })
            .collect();
        Plane::from_fn(k.width, k.height, |x, y| {
            let r = k.ray(x as f32 + 0.5, y as f32 + 0.5);
            let d = q.rotate(r);
            let n = (d[0] * d[0] + d[1] * d[1] + d[2] * d[2]).sqrt();
            let u = d[0].atan2(-d[2]) * ppr;
            let v = -(d[1] / n).clamp(-1.0, 1.0).asin() * ppr;
            for (rect, tex) in rects.iter().zip(&self.textures).rev() {
                if u >= rect[0] && u < rect[2] && v >= rect[1] && v < rect[3] {
                    return tex[world].at(u - rect[0], v - rect[1]);
                }
            }
            self.panorama[world].at(u, v)
        })
        .expect("nonempty")
    }
}

impl Sequence for SyntheticSequence {
    fn name(&self) -> &str {
        self.spec.name
    }

    fn plane_scale(&self) -> u8 {
        2
    }

    fn eyes(&self) -> &[EyeIntrinsics] {
        &self.eyes
    }

    fn frames(&self) -> &[FrameMeta] {
        &self.frames
    }

    fn load(&self, index: usize) -> Result<Vec<Plane>, LabError> {
        Ok(self
            .eyes
            .iter()
            .map(|&k| self.render_eye(k, index))
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounce_folds_between_the_walls() {
        for (x, want) in [
            (0.0, 0.0),
            (5.0, 5.0),
            (12.0, 8.0),
            (20.0, 0.0),
            (-12.0, -8.0),
            (36.0, -4.0),
        ] {
            assert!((fold(x, 10.0) - want).abs() < 1e-5, "{x}");
        }
    }

    #[test]
    fn head_rotation_moves_the_panorama_not_the_frame_ids() {
        let spec = catalog(64, 4)
            .into_iter()
            .find(|s| s.name == "yaw")
            .unwrap();
        let seq = SyntheticSequence::new(spec, 2, 64, 64, 4).unwrap();
        assert_eq!(seq.frames()[3].frame_id, 4);
        assert_eq!(
            seq.frames()[1].render_ns - seq.frames()[0].render_ns,
            FRAME_NS
        );
        let a = seq.load(0).unwrap();
        let b = seq.load(3).unwrap();
        assert_eq!(a.len(), 2);
        assert_ne!(a[0], b[0]);
        assert!(SyntheticSequence::new(catalog(64, 4).remove(0), 3, 64, 64, 4).is_err());
    }
}
