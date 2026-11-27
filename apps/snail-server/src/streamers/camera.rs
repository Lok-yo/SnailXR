//! Stable spectator camera (RFC-0010 R7): follows the head with an
//! exponential `slerp`, levels most of the roll and catches up quickly in
//! fast turns. Pure; the GPU pass reprojects the eye to its orientation.

/// Time constant at rest, in seconds.
const TAU_SLOW_S: f32 = 0.25;
/// Time constant in fast turns, in seconds.
const TAU_FAST_S: f32 = 0.08;
/// Head speed where the filter starts to speed up, in °/s.
const FAST_FROM_DEG_S: f32 = 60.0;
/// Head speed where it reaches [`TAU_FAST_S`], in °/s.
const FAST_FULL_DEG_S: f32 = 180.0;
/// Share of the head roll removed from the camera.
const ROLL_LEVELING: f32 = 0.8;
/// A jump larger than this between camera and head (recenter, teleport of
/// the tracking space) restarts the filter.
const RESET_ANGLE_DEG: f32 = 45.0;
/// A pause longer than this restarts the filter.
const RESET_GAP_NS: u64 = 500_000_000;

/// Unit quaternion `[x, y, z, w]`.
pub type Quat = [f32; 4];

/// The filter state.
#[derive(Clone, Copy, Debug, Default)]
pub struct SpectatorCamera {
    camera: Option<Quat>,
    last_head: Option<Quat>,
    last_ns: u64,
}

impl SpectatorCamera {
    /// Forgets the state (recenter, pause, scene change).
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    /// Camera orientation for a frame rendered with head orientation `head`
    /// at `now_ns`.
    pub fn update(&mut self, head: Quat, now_ns: u64) -> Quat {
        let head = normalize(head);
        let target = level_roll(head, ROLL_LEVELING);
        let dt_ns = if now_ns < self.last_ns {
            self.reset();
            0
        } else {
            now_ns - self.last_ns
        };
        let restart = match self.camera {
            None => true,
            Some(camera) => dt_ns > RESET_GAP_NS || angle_deg(camera, target) > RESET_ANGLE_DEG,
        };
        if restart {
            self.camera = Some(target);
            self.last_head = Some(head);
            self.last_ns = now_ns;
            return target;
        }
        if dt_ns == 0 {
            return self.camera.unwrap_or(target);
        }
        let dt = (dt_ns as f32 * 1.0e-9).clamp(1.0e-4, RESET_GAP_NS as f32 * 1.0e-9);
        let speed = self
            .last_head
            .map_or(0.0, |last| angle_deg(last, head) / dt);
        let fast =
            ((speed - FAST_FROM_DEG_S) / (FAST_FULL_DEG_S - FAST_FROM_DEG_S)).clamp(0.0, 1.0);
        let tau = TAU_SLOW_S + (TAU_FAST_S - TAU_SLOW_S) * fast;
        let alpha = 1.0 - (-dt / tau).exp();
        let camera = slerp(self.camera.unwrap_or(target), target, alpha);
        self.camera = Some(camera);
        self.last_head = Some(head);
        self.last_ns = now_ns;
        camera
    }
}

fn normalize(q: Quat) -> Quat {
    let n = (q[0] * q[0] + q[1] * q[1] + q[2] * q[2] + q[3] * q[3]).sqrt();
    if !n.is_finite() || n < 1.0e-6 {
        return [0.0, 0.0, 0.0, 1.0];
    }
    [q[0] / n, q[1] / n, q[2] / n, q[3] / n]
}

fn dot(a: Quat, b: Quat) -> f32 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2] + a[3] * b[3]
}

/// Angle between two orientations, in degrees.
pub fn angle_deg(a: Quat, b: Quat) -> f32 {
    let d = dot(normalize(a), normalize(b)).abs().min(1.0);
    2.0 * d.acos().to_degrees()
}

/// Spherical interpolation along the shortest arc.
pub fn slerp(a: Quat, b: Quat, t: f32) -> Quat {
    let mut d = dot(a, b);
    let b = if d < 0.0 {
        d = -d;
        [-b[0], -b[1], -b[2], -b[3]]
    } else {
        b
    };
    if d > 0.9995 {
        return normalize([
            a[0] + (b[0] - a[0]) * t,
            a[1] + (b[1] - a[1]) * t,
            a[2] + (b[2] - a[2]) * t,
            a[3] + (b[3] - a[3]) * t,
        ]);
    }
    let theta = d.acos();
    let sin = theta.sin();
    let wa = ((1.0 - t) * theta).sin() / sin;
    let wb = (t * theta).sin() / sin;
    normalize([
        a[0] * wa + b[0] * wb,
        a[1] * wa + b[1] * wb,
        a[2] * wa + b[2] * wb,
        a[3] * wa + b[3] * wb,
    ])
}

/// Rotates `v` by `q`.
pub fn rotate(q: Quat, v: [f32; 3]) -> [f32; 3] {
    let [x, y, z, w] = q;
    let u = [x, y, z];
    let uv = cross(u, v);
    let uuv = cross(u, uv);
    [
        v[0] + 2.0 * (w * uv[0] + uuv[0]),
        v[1] + 2.0 * (w * uv[1] + uuv[1]),
        v[2] + 2.0 * (w * uv[2] + uuv[2]),
    ]
}

fn cross(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

fn norm3(v: [f32; 3]) -> Option<[f32; 3]> {
    let n = (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt();
    (n > 1.0e-5).then(|| [v[0] / n, v[1] / n, v[2] / n])
}

/// Same forward direction as `head`, with `amount` of its roll removed
/// (world up is +Y, forward is −Z).
pub fn level_roll(head: Quat, amount: f32) -> Quat {
    let forward = rotate(head, [0.0, 0.0, -1.0]);
    let up = rotate(head, [0.0, 1.0, 0.0]);
    // World up made perpendicular to the view; smoothly fade out near the
    // vertical poles so looking up/down never snaps.
    let f_dot_y = forward[1];
    let abs_y = f_dot_y.abs();
    let fade = if abs_y <= 0.85 {
        1.0
    } else if abs_y >= 0.98 {
        0.0
    } else {
        let t = (abs_y - 0.85) / (0.98 - 0.85);
        1.0 - t * t * (3.0 - 2.0 * t)
    };
    let effective = amount * fade;
    if effective <= 1.0e-4 {
        return head;
    }
    let Some(level_up) = norm3([
        -f_dot_y * forward[0],
        1.0 - f_dot_y * forward[1],
        -f_dot_y * forward[2],
    ]) else {
        return head;
    };
    let dot_u = (up[0] * level_up[0] + up[1] * level_up[1] + up[2] * level_up[2]).clamp(-1.0, 1.0);
    let c = cross(up, level_up);
    let sin_u = c[0] * forward[0] + c[1] * forward[1] + c[2] * forward[2];
    let angle = sin_u.atan2(dot_u) * effective;
    let (s, cs) = angle.sin_cos();
    let f_cross_up = cross(forward, up);
    let rotated_up = [
        up[0] * cs + f_cross_up[0] * s,
        up[1] * cs + f_cross_up[1] * s,
        up[2] * cs + f_cross_up[2] * s,
    ];
    let Some(up) = norm3(rotated_up) else {
        return head;
    };
    from_forward_up(forward, up).unwrap_or(head)
}

/// Orientation whose −Z is `forward` and +Y is `up` (re-orthogonalized).
fn from_forward_up(forward: [f32; 3], up: [f32; 3]) -> Option<Quat> {
    let z = norm3([-forward[0], -forward[1], -forward[2]])?;
    let x = norm3(cross(up, z))?;
    let y = cross(z, x);
    // Columns x, y, z form the rotation matrix.
    let (m00, m01, m02) = (x[0], y[0], z[0]);
    let (m10, m11, m12) = (x[1], y[1], z[1]);
    let (m20, m21, m22) = (x[2], y[2], z[2]);
    let trace = m00 + m11 + m22;
    let q = if trace > 0.0 {
        let s = (trace + 1.0).sqrt() * 2.0;
        [(m21 - m12) / s, (m02 - m20) / s, (m10 - m01) / s, 0.25 * s]
    } else if m00 > m11 && m00 > m22 {
        let s = (1.0 + m00 - m11 - m22).sqrt() * 2.0;
        [0.25 * s, (m01 + m10) / s, (m02 + m20) / s, (m21 - m12) / s]
    } else if m11 > m22 {
        let s = (1.0 + m11 - m00 - m22).sqrt() * 2.0;
        [(m01 + m10) / s, 0.25 * s, (m12 + m21) / s, (m02 - m20) / s]
    } else {
        let s = (1.0 + m22 - m00 - m11).sqrt() * 2.0;
        [(m02 + m20) / s, (m12 + m21) / s, 0.25 * s, (m10 - m01) / s]
    };
    Some(normalize(q))
}

#[cfg(test)]
mod tests {
    use super::*;

    const FRAME_NS: u64 = 11_111_111;

    fn axis_angle(axis: [f32; 3], deg: f32) -> Quat {
        let h = deg.to_radians() * 0.5;
        [
            axis[0] * h.sin(),
            axis[1] * h.sin(),
            axis[2] * h.sin(),
            h.cos(),
        ]
    }

    fn mul(a: Quat, b: Quat) -> Quat {
        [
            a[3] * b[0] + a[0] * b[3] + a[1] * b[2] - a[2] * b[1],
            a[3] * b[1] - a[0] * b[2] + a[1] * b[3] + a[2] * b[0],
            a[3] * b[2] + a[0] * b[1] - a[1] * b[0] + a[2] * b[3],
            a[3] * b[3] - a[0] * b[0] - a[1] * b[1] - a[2] * b[2],
        ]
    }

    fn roll_deg(q: Quat) -> f32 {
        let up = rotate(q, [0.0, 1.0, 0.0]);
        let right = rotate(q, [1.0, 0.0, 0.0]);
        right[1].atan2(up[1]).to_degrees()
    }

    #[test]
    fn level_roll_keeps_the_view_and_removes_most_roll() {
        let head = mul(
            axis_angle([0.0, 1.0, 0.0], 30.0),
            axis_angle([0.0, 0.0, 1.0], 20.0),
        );
        let leveled = level_roll(head, ROLL_LEVELING);
        let f1 = rotate(head, [0.0, 0.0, -1.0]);
        let f2 = rotate(leveled, [0.0, 0.0, -1.0]);
        assert!((f1[0] - f2[0]).abs() < 1.0e-4 && (f1[2] - f2[2]).abs() < 1.0e-4);
        let roll = roll_deg(leveled).abs();
        assert!((3.0..5.0).contains(&roll), "{roll}");
        assert!(angle_deg(level_roll(head, 0.0), head) < 0.05);
    }

    #[test]
    fn steady_head_converges_and_tremor_is_damped() {
        let mut camera = SpectatorCamera::default();
        let base = axis_angle([0.0, 1.0, 0.0], 10.0);
        let mut worst = 0.0_f32;
        for i in 0..900 {
            // ±0.8° yaw tremor at 9 Hz.
            let wobble = 0.8 * ((i as f32) * 0.628).sin();
            let head = mul(base, axis_angle([0.0, 1.0, 0.0], wobble));
            let out = camera.update(head, i * FRAME_NS);
            if i > 300 {
                worst = worst.max(angle_deg(out, base));
            }
        }
        assert!(worst < 0.25, "residual tremor {worst}°");
    }

    #[test]
    fn fast_turns_are_followed_closely() {
        let mut camera = SpectatorCamera::default();
        let mut lag = 0.0_f32;
        for i in 0..90 {
            // 150°/s turn for one second (stays below the reset jump).
            let head = axis_angle([0.0, 1.0, 0.0], 150.0 * i as f32 / 90.0);
            let out = camera.update(head, i * FRAME_NS);
            lag = angle_deg(out, head);
        }
        // τ shrinks toward 80 ms: lag ≈ speed × τ.
        assert!(lag < 20.0, "lag {lag}°");
        assert!(lag > 5.0, "lag {lag}° (the camera should still smooth)");
    }

    #[test]
    fn jumps_and_pauses_restart() {
        let mut camera = SpectatorCamera::default();
        camera.update(axis_angle([0.0, 1.0, 0.0], 0.0), 0);
        let turned = axis_angle([0.0, 1.0, 0.0], 90.0);
        let out = camera.update(turned, FRAME_NS);
        // f32 `acos` near 1 resolves about 0.04°.
        assert!(angle_deg(out, turned) < 0.1);
        let back = axis_angle([0.0, 1.0, 0.0], 80.0);
        let out = camera.update(back, FRAME_NS + RESET_GAP_NS + 1);
        assert!(angle_deg(out, back) < 0.1);
    }
}
