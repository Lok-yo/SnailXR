//! Deterministic synthetic scenes with known motion, for the unit tests and
//! the offline laboratory (PR-3). Textures are continuous functions, so
//! sub-pixel shifts are exact rather than resampled.

use crate::geometry::{EyeIntrinsics, Quat};
use crate::plane::Plane;

/// Small deterministic generator (xorshift64*).
#[derive(Clone, Debug)]
pub struct Rng(u64);

impl Rng {
    /// Seeded generator; seed 0 is remapped.
    pub const fn new(seed: u64) -> Self {
        Self(if seed == 0 {
            0x9E37_79B9_7F4A_7C15
        } else {
            seed
        })
    }

    /// Next 64 random bits.
    pub fn next_u64(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    /// Uniform in `[0, 1)`.
    pub fn unit(&mut self) -> f32 {
        (self.next_u64() >> 40) as f32 / (1u64 << 24) as f32
    }
}

/// Sum of oriented sinusoids: a smooth, non-periodic-looking texture.
#[derive(Clone, Debug)]
pub struct Texture {
    waves: Vec<([f32; 2], f32)>,
}

impl Texture {
    /// Texture with wavelengths between 8 and 40 pixels.
    pub fn new(seed: u64) -> Self {
        let mut rng = Rng::new(seed);
        let waves = (0..7)
            .map(|_| {
                let angle = rng.unit() * std::f32::consts::TAU;
                let wavelength = 8.0 + 32.0 * rng.unit();
                let k = std::f32::consts::TAU / wavelength;
                (
                    [angle.cos() * k, angle.sin() * k],
                    rng.unit() * std::f32::consts::TAU,
                )
            })
            .collect();
        Self { waves }
    }

    /// Value in `0..=255` at continuous coordinates.
    pub fn at(&self, x: f32, y: f32) -> u8 {
        let s: f32 = self
            .waves
            .iter()
            .map(|(k, p)| (k[0] * x + k[1] * y + p).sin())
            .sum();
        (128.0 + 110.0 * s / self.waves.len() as f32 * 2.0).clamp(0.0, 255.0) as u8
    }
}

/// `width × height` texture whose content is moved by `shift` pixels.
pub fn textured(width: usize, height: usize, shift: [f32; 2], seed: u64) -> Plane {
    let t = Texture::new(seed);
    Plane::from_fn(width, height, |x, y| {
        t.at(x as f32 + 0.5 - shift[0], y as f32 + 0.5 - shift[1])
    })
    .expect("nonempty")
}

/// Direction-dependent environment seen through `intrinsics` with head
/// orientation `q`: rotating the head only re-projects it, so a correct head
/// compensation sees no motion.
pub fn environment(intrinsics: EyeIntrinsics, q: Quat) -> Plane {
    let mut rng = Rng::new(77);
    let waves: Vec<([f32; 3], f32, f32)> = (0..7)
        .map(|_| {
            let z = rng.unit() * 2.0 - 1.0;
            let a = rng.unit() * std::f32::consts::TAU;
            let r = (1.0 - z * z).sqrt();
            (
                [r * a.cos(), r * a.sin(), z],
                10.0 + 25.0 * rng.unit(),
                rng.unit() * std::f32::consts::TAU,
            )
        })
        .collect();
    Plane::from_fn(intrinsics.width, intrinsics.height, |x, y| {
        let r = intrinsics.ray(x as f32 + 0.5, y as f32 + 0.5);
        let n = (r[0] * r[0] + r[1] * r[1] + r[2] * r[2]).sqrt();
        let d = q.rotate([r[0] / n, r[1] / n, r[2] / n]);
        let s: f32 = waves
            .iter()
            .map(|(dir, f, p)| ((dir[0] * d[0] + dir[1] * d[1] + dir[2] * d[2]) * f + p).sin())
            .sum();
        (128.0 + 110.0 * s / waves.len() as f32 * 2.0).clamp(0.0, 255.0) as u8
    })
    .expect("nonempty")
}

/// A textured rectangle moving at constant velocity over a static textured
/// background.
#[derive(Clone, Debug)]
pub struct Scene {
    /// Plane width.
    pub width: usize,
    /// Plane height.
    pub height: usize,
    background: Texture,
    object: Texture,
    /// Top-left corner of the object at `t = 0`.
    pub origin: [f32; 2],
    /// Object size.
    pub size: [f32; 2],
    /// Object velocity in pixels per frame.
    pub velocity: [f32; 2],
}

impl Scene {
    /// Default scene used by the tests.
    pub fn object_over_background(width: usize, height: usize) -> Self {
        Self {
            width,
            height,
            background: Texture::new(21),
            object: Texture::new(99),
            origin: [width as f32 * 0.3, height as f32 * 0.3],
            size: [width as f32 * 0.35, height as f32 * 0.4],
            velocity: [3.0, 1.0],
        }
    }

    fn rect(&self, t: f32) -> [f32; 4] {
        let x0 = self.origin[0] + self.velocity[0] * t;
        let y0 = self.origin[1] + self.velocity[1] * t;
        [x0, y0, x0 + self.size[0], y0 + self.size[1]]
    }

    /// Renders the scene at time `t` (frames).
    pub fn render(&self, t: f32) -> Plane {
        let r = self.rect(t);
        Plane::from_fn(self.width, self.height, |x, y| {
            let (px, py) = (x as f32 + 0.5, y as f32 + 0.5);
            if px >= r[0] && px < r[2] && py >= r[1] && py < r[3] {
                self.object.at(px - r[0], py - r[1])
            } else {
                self.background.at(px, py)
            }
        })
        .expect("nonempty")
    }

    /// `Some(true)` if the square block is entirely on the object at `t` (and
    /// therefore came from the object at `t − 1`), `Some(false)` if it is
    /// entirely background at both `t` and `t − 1`, `None` if mixed.
    pub fn block_class(&self, x0: f32, y0: f32, size: f32, t: f32) -> Option<bool> {
        let inside =
            |r: [f32; 4]| x0 >= r[0] && y0 >= r[1] && x0 + size <= r[2] && y0 + size <= r[3];
        let disjoint =
            |r: [f32; 4]| x0 + size <= r[0] || y0 + size <= r[1] || x0 >= r[2] || y0 >= r[3];
        if inside(self.rect(t)) {
            Some(true)
        } else if disjoint(self.rect(t)) && disjoint(self.rect(t - 1.0)) {
            Some(false)
        } else {
            None
        }
    }
}
