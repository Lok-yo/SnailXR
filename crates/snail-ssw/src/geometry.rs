//! Head compensation (RFC-0007 §1): re-render the previous frame from the
//! orientation of the current one, so the estimator only sees scene motion.
//!
//! Conventions match OpenXR/OpenVR and `snail_core::Pose`: right-handed view
//! space with +x right, +y up and −z forward; quaternions are `[x, y, z, w]`
//! and rotate view space into the tracking space.

use crate::plane::{Plane, PlaneRef};

/// Unit quaternion `[x, y, z, w]`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Quat(pub [f32; 4]);

impl Quat {
    /// Identity rotation.
    pub const IDENTITY: Self = Self([0.0, 0.0, 0.0, 1.0]);

    /// Rotation of `angle` radians about the unit `axis`.
    pub fn from_axis_angle(axis: [f32; 3], angle: f32) -> Self {
        let (s, c) = (angle * 0.5).sin_cos();
        Self([axis[0] * s, axis[1] * s, axis[2] * s, c])
    }

    /// Normalized copy, or `None` for a zero or non-finite quaternion.
    pub fn normalized(self) -> Option<Self> {
        let n = self.0.iter().map(|v| v * v).sum::<f32>().sqrt();
        if !n.is_finite() || n < 1e-6 {
            return None;
        }
        Some(Self(self.0.map(|v| v / n)))
    }

    /// Conjugate (inverse for unit quaternions).
    pub const fn conjugate(self) -> Self {
        let [x, y, z, w] = self.0;
        Self([-x, -y, -z, w])
    }

    /// Hamilton product `self * rhs` (apply `rhs` first).
    pub fn compose(self, rhs: Self) -> Self {
        let [ax, ay, az, aw] = self.0;
        let [bx, by, bz, bw] = rhs.0;
        Self([
            aw * bx + ax * bw + ay * bz - az * by,
            aw * by - ax * bz + ay * bw + az * bx,
            aw * bz + ax * by - ay * bx + az * bw,
            aw * bw - ax * bx - ay * by - az * bz,
        ])
    }

    /// Rotates a vector.
    pub fn rotate(self, v: [f32; 3]) -> [f32; 3] {
        let [x, y, z, w] = self.0;
        let u = [x, y, z];
        let uv = cross(u, v);
        let uuv = cross(u, uv);
        [
            v[0] + 2.0 * (w * uv[0] + uuv[0]),
            v[1] + 2.0 * (w * uv[1] + uuv[1]),
            v[2] + 2.0 * (w * uv[2] + uuv[2]),
        ]
    }

    /// 3×3 row-major rotation matrix.
    pub fn matrix(self) -> [[f32; 3]; 3] {
        let c0 = self.rotate([1.0, 0.0, 0.0]);
        let c1 = self.rotate([0.0, 1.0, 0.0]);
        let c2 = self.rotate([0.0, 0.0, 1.0]);
        [
            [c0[0], c1[0], c2[0]],
            [c0[1], c1[1], c2[1]],
            [c0[2], c1[2], c2[2]],
        ]
    }
}

impl std::ops::Mul for Quat {
    type Output = Self;

    /// Hamilton product (apply `rhs` first).
    fn mul(self, rhs: Self) -> Self {
        self.compose(rhs)
    }
}

fn cross(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

/// Per-eye projection as tangents of the half-angles (OpenXR `XrFovf`
/// tangents; OpenVR `GetProjectionRaw` with top/bottom sign-flipped) and the
/// encoded eye resolution.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct EyeIntrinsics {
    /// `tan(angleLeft)`, negative for a normal frustum.
    pub tan_left: f32,
    /// `tan(angleRight)`.
    pub tan_right: f32,
    /// `tan(angleUp)`.
    pub tan_up: f32,
    /// `tan(angleDown)`, negative for a normal frustum.
    pub tan_down: f32,
    /// Eye image width in pixels.
    pub width: usize,
    /// Eye image height in pixels.
    pub height: usize,
}

impl EyeIntrinsics {
    /// Symmetric frustum with half-angle tangent `tan_half` on both axes.
    pub const fn symmetric(tan_half: f32, width: usize, height: usize) -> Self {
        Self {
            tan_left: -tan_half,
            tan_right: tan_half,
            tan_up: tan_half,
            tan_down: -tan_half,
            width,
            height,
        }
    }

    /// Same projection at another resolution (e.g. the ½-res luma).
    pub const fn scaled_to(self, width: usize, height: usize) -> Self {
        Self {
            width,
            height,
            ..self
        }
    }

    /// View-space ray (`z = −1`) through continuous pixel coordinates.
    pub fn ray(&self, x: f32, y: f32) -> [f32; 3] {
        let u = x / self.width as f32;
        let v = y / self.height as f32;
        [
            self.tan_left + u * (self.tan_right - self.tan_left),
            self.tan_up - v * (self.tan_up - self.tan_down),
            -1.0,
        ]
    }

    /// Continuous pixel coordinates of a view-space direction, or `None`
    /// when it points backwards.
    pub fn project(&self, d: [f32; 3]) -> Option<[f32; 2]> {
        if d[2] > -1e-6 {
            return None;
        }
        let tx = d[0] / -d[2];
        let ty = d[1] / -d[2];
        Some([
            (tx - self.tan_left) / (self.tan_right - self.tan_left) * self.width as f32,
            (self.tan_up - ty) / (self.tan_up - self.tan_down) * self.height as f32,
        ])
    }
}

/// Re-renders `previous` (seen with orientation `previous_q`) from
/// `current_q`, rotation only. Returns the warped plane and a validity mask
/// (`false` where the source falls outside the previous image).
pub fn prewarp_rotation(
    previous: PlaneRef<'_>,
    intrinsics: EyeIntrinsics,
    previous_q: Quat,
    current_q: Quat,
) -> (Plane, Vec<bool>) {
    let width = previous.width();
    let height = previous.height();
    let k = intrinsics.scaled_to(width, height);
    // Direction seen at a current pixel, expressed in the previous view space.
    let rel = previous_q.conjugate() * current_q;
    let m = rel.matrix();
    let mut valid = vec![false; width * height];
    let mut out = Plane::filled(width, height, 0).expect("nonempty view");
    for y in 0..height {
        for x in 0..width {
            let r = k.ray(x as f32 + 0.5, y as f32 + 0.5);
            let d = [
                m[0][0] * r[0] + m[0][1] * r[1] + m[0][2] * r[2],
                m[1][0] * r[0] + m[1][1] * r[1] + m[1][2] * r[2],
                m[2][0] * r[0] + m[2][1] * r[1] + m[2][2] * r[2],
            ];
            let Some([px, py]) = k.project(d) else {
                continue;
            };
            if px < 0.0 || py < 0.0 || px > width as f32 || py > height as f32 {
                continue;
            }
            valid[y * width + x] = true;
            *out.at_mut(x, y) = previous.sample(px, py).round() as u8;
        }
    }
    (out, valid)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn close(a: [f32; 3], b: [f32; 3]) -> bool {
        a.iter().zip(b).all(|(x, y)| (x - y).abs() < 1e-5)
    }

    #[test]
    fn quaternion_rotation_matches_right_hand_rule() {
        let yaw = Quat::from_axis_angle([0.0, 1.0, 0.0], std::f32::consts::FRAC_PI_2);
        // Turning left 90° about +y maps forward (−z) to left (−x).
        assert!(close(yaw.rotate([0.0, 0.0, -1.0]), [-1.0, 0.0, 0.0]));
        assert!(close(
            yaw.conjugate().rotate(yaw.rotate([0.3, 0.2, 0.1])),
            [0.3, 0.2, 0.1]
        ));
        let pitch = Quat::from_axis_angle([1.0, 0.0, 0.0], 0.3);
        let both = yaw * pitch;
        assert!(close(
            both.rotate([0.0, 0.0, -1.0]),
            yaw.rotate(pitch.rotate([0.0, 0.0, -1.0]))
        ));
        assert!(Quat([0.0; 4]).normalized().is_none());
    }

    #[test]
    fn ray_and_project_are_inverse() {
        let k = EyeIntrinsics {
            tan_left: -1.0,
            tan_right: 0.8,
            tan_up: 0.9,
            tan_down: -1.1,
            width: 200,
            height: 220,
        };
        for (x, y) in [(0.0, 0.0), (100.0, 110.0), (37.5, 201.25)] {
            let p = k.project(k.ray(x, y)).unwrap();
            assert!((p[0] - x).abs() < 1e-3 && (p[1] - y).abs() < 1e-3);
        }
        assert!(k.project([0.0, 0.0, 1.0]).is_none());
        // Image center of a symmetric frustum looks straight ahead.
        let s = EyeIntrinsics::symmetric(1.0, 100, 100);
        assert!(close(s.ray(50.0, 50.0), [0.0, 0.0, -1.0]));
        assert!(close(s.ray(0.0, 0.0), [-1.0, 1.0, -1.0]));
    }

    #[test]
    fn identity_prewarp_is_a_copy_and_yaw_shifts_content() {
        let plane = Plane::from_fn(64, 48, |x, y| ((x * 7 + y * 3) % 251) as u8).unwrap();
        let k = EyeIntrinsics::symmetric(1.0, 64, 48);
        let (same, valid) = prewarp_rotation(plane.view(), k, Quat::IDENTITY, Quat::IDENTITY);
        assert!(valid.iter().all(|&v| v));
        assert_eq!(same, plane);
        // Head turned left: what was on the left of the previous image now
        // appears further right, and the left border has no source.
        let left = Quat::from_axis_angle([0.0, 1.0, 0.0], 0.1);
        let (_, valid) = prewarp_rotation(plane.view(), k, Quat::IDENTITY, left);
        assert!(!valid[24 * 64]);
        assert!(valid[24 * 64 + 63]);
    }
}
