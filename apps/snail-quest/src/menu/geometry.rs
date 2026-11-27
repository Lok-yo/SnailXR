//! Vector and quaternion helpers for placing the menu layers.
//!
//! OpenXR conventions: right-handed, +Y up, -Z forward, quaternions `[x, y,
//! z, w]`. A quad layer faces +Z of its pose and its image row 0 is at +Y.

use snail_openxr_client::{DesktopShape, RigidPose};

pub(crate) type Vec3 = [f32; 3];
pub(crate) type Quat = [f32; 4];

pub(crate) const UP: Vec3 = [0.0, 1.0, 0.0];

pub(crate) fn add(a: Vec3, b: Vec3) -> Vec3 {
    [a[0] + b[0], a[1] + b[1], a[2] + b[2]]
}

pub(crate) fn sub(a: Vec3, b: Vec3) -> Vec3 {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

pub(crate) fn scale(a: Vec3, factor: f32) -> Vec3 {
    [a[0] * factor, a[1] * factor, a[2] * factor]
}

pub(crate) fn dot(a: Vec3, b: Vec3) -> f32 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

pub(crate) fn cross(a: Vec3, b: Vec3) -> Vec3 {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

pub(crate) fn length(a: Vec3) -> f32 {
    dot(a, a).sqrt()
}

/// `a` scaled to unit length, or `None` when it is (nearly) zero or not finite.
pub(crate) fn normalize(a: Vec3) -> Option<Vec3> {
    let len = length(a);
    (len.is_finite() && len > 1e-6).then(|| scale(a, 1.0 / len))
}

/// Angle in radians between two unit vectors (accurate for tiny angles).
pub(crate) fn angle_between(a: Vec3, b: Vec3) -> f32 {
    length(cross(a, b)).atan2(dot(a, b))
}

pub(crate) fn conjugate(q: Quat) -> Quat {
    [-q[0], -q[1], -q[2], q[3]]
}

pub(crate) fn mul_quat(a: Quat, b: Quat) -> Quat {
    [
        a[3] * b[0] + a[0] * b[3] + a[1] * b[2] - a[2] * b[1],
        a[3] * b[1] - a[0] * b[2] + a[1] * b[3] + a[2] * b[0],
        a[3] * b[2] + a[0] * b[1] - a[1] * b[0] + a[2] * b[3],
        a[3] * b[3] - a[0] * b[0] - a[1] * b[1] - a[2] * b[2],
    ]
}

pub(crate) fn rotate(q: Quat, v: Vec3) -> Vec3 {
    // v' = v + 2w(u × v) + 2u × (u × v), with u the vector part of q.
    let u = [q[0], q[1], q[2]];
    let t = scale(cross(u, v), 2.0);
    add(add(v, scale(t, q[3])), cross(u, t))
}

/// Rotation of `yaw` radians about +Y.
pub(crate) fn yaw_rotation(yaw: f32) -> Quat {
    let half = yaw * 0.5;
    [0.0, half.sin(), 0.0, half.cos()]
}

/// Rotation of `pitch` radians about +X (negative tilts +Z upward toward viewer).
pub(crate) fn pitch_rotation(pitch: f32) -> Quat {
    let half = pitch * 0.5;
    [half.sin(), 0.0, 0.0, half.cos()]
}

/// Shared vertical gap, forward offset and ergonomic tilt of the anchored
/// virtual keyboard and its collapsed bubble.
const KEYBOARD_GAP_M: f32 = 0.04;
const KEYBOARD_FORWARD_OFFSET_M: f32 = 0.03;
const KEYBOARD_TILT_RAD: f32 = 18.0 * core::f32::consts::PI / 180.0;

/// Anchors a virtual keyboard quad directly below a flat screen quad, tilted
/// slightly upward toward the viewer so it moves and scales with the screen.
pub(crate) fn keyboard_below_quad(
    screen_pose: RigidPose,
    screen_size: [f32; 2],
    keyboard_aspect: f32,
) -> (RigidPose, [f32; 2]) {
    const MIN_WIDTH_M: f32 = 0.65;
    const MAX_WIDTH_M: f32 = 1.35;

    let kbd_w = (screen_size[0] * 0.72).clamp(MIN_WIDTH_M, MAX_WIDTH_M);
    let kbd_h = kbd_w / keyboard_aspect.max(0.5);
    let half_h = kbd_h * 0.5;
    let y_top = -screen_size[1] * 0.5 - KEYBOARD_GAP_M;
    let local_center = [
        0.0,
        y_top - half_h * KEYBOARD_TILT_RAD.cos(),
        KEYBOARD_FORWARD_OFFSET_M + half_h * KEYBOARD_TILT_RAD.sin(),
    ];
    let position = add(
        screen_pose.position,
        rotate(screen_pose.orientation, local_center),
    );
    let orientation = mul_quat(screen_pose.orientation, pitch_rotation(-KEYBOARD_TILT_RAD));
    (
        RigidPose {
            position,
            orientation,
        },
        [kbd_w, kbd_h],
    )
}

/// Anchors the collapsed keyboard bubble below the bottom-left corner of a
/// flat screen quad, returning `(pose, diameter_m)`.
pub(crate) fn keyboard_bubble_below_quad(
    screen_pose: RigidPose,
    screen_size: [f32; 2],
) -> (RigidPose, f32) {
    const MIN_DIAMETER_M: f32 = 0.05;
    const MAX_DIAMETER_M: f32 = 0.09;

    let diameter = (screen_size[0] * 0.06).clamp(MIN_DIAMETER_M, MAX_DIAMETER_M);
    let half_d = diameter * 0.5;
    let y_top = -screen_size[1] * 0.5 - KEYBOARD_GAP_M;
    let local_center = [
        -screen_size[0] * 0.5 + half_d,
        y_top - half_d * KEYBOARD_TILT_RAD.cos(),
        KEYBOARD_FORWARD_OFFSET_M + half_d * KEYBOARD_TILT_RAD.sin(),
    ];
    let position = add(
        screen_pose.position,
        rotate(screen_pose.orientation, local_center),
    );
    let orientation = mul_quat(screen_pose.orientation, pitch_rotation(-KEYBOARD_TILT_RAD));
    (
        RigidPose {
            position,
            orientation,
        },
        diameter,
    )
}

/// Anchors the collapsed keyboard bubble below the bottom-left corner of any
/// desktop composition shape (flat quad or curved cylinder). On a curved
/// cylinder it follows the left end of the arc and faces inward toward the user.
pub(crate) fn keyboard_bubble_below_desktop(shape: DesktopShape) -> (RigidPose, f32) {
    match shape {
        DesktopShape::Quad { pose, size } => keyboard_bubble_below_quad(pose, size),
        DesktopShape::Cylinder {
            pose,
            radius,
            central_angle,
            aspect_ratio,
        } => {
            const MIN_DIAMETER_M: f32 = 0.05;
            const MAX_DIAMETER_M: f32 = 0.09;

            let arc_w = (radius * central_angle).max(0.5);
            let height = (arc_w / aspect_ratio.max(0.25)).max(0.25);
            let diameter = (arc_w * 0.06).clamp(MIN_DIAMETER_M, MAX_DIAMETER_M);
            let half_d = diameter * 0.5;
            let safe_radius = radius.max(0.1);
            // Left end of the cylinder arc, inset by half the bubble diameter so
            // the bubble's left edge aligns with the screen's left edge.
            let angle = (-central_angle * 0.5 + half_d / safe_radius).min(0.0);
            let edge_local = [safe_radius * angle.sin(), 0.0, -safe_radius * angle.cos()];
            let edge_pos = add(pose.position, rotate(pose.orientation, edge_local));
            // Tangent orientation facing inward toward the cylinder axis/viewer.
            let edge_orient = mul_quat(pose.orientation, yaw_rotation(-angle));
            let y_top = -height * 0.5 - KEYBOARD_GAP_M;
            let offset_in_edge = [
                0.0,
                y_top - half_d * KEYBOARD_TILT_RAD.cos(),
                KEYBOARD_FORWARD_OFFSET_M + half_d * KEYBOARD_TILT_RAD.sin(),
            ];
            let position = add(edge_pos, rotate(edge_orient, offset_in_edge));
            let orientation = mul_quat(edge_orient, pitch_rotation(-KEYBOARD_TILT_RAD));
            (
                RigidPose {
                    position,
                    orientation,
                },
                diameter,
            )
        }
    }
}

/// Linear interpolation between two 3D vectors.
pub(crate) fn lerp_vec3(a: Vec3, b: Vec3, t: f32) -> Vec3 {
    [
        a[0] + (b[0] - a[0]) * t,
        a[1] + (b[1] - a[1]) * t,
        a[2] + (b[2] - a[2]) * t,
    ]
}

/// Intersects the ray `origin + t·direction` with a circular disc of `diameter`
/// lying on the front face of `pose`.
pub(crate) fn ray_hit_disc(
    origin: Vec3,
    direction: Vec3,
    pose: RigidPose,
    diameter: f32,
) -> Option<QuadHit> {
    let hit = ray_hit_quad(origin, direction, pose, [diameter, diameter]).filter(|h| h.inside)?;
    let radius = diameter * 0.5;
    let dist_sq = hit.local[0] * hit.local[0] + hit.local[1] * hit.local[1];
    (dist_sq <= radius * radius).then_some(hit)
}

/// Anchors a virtual keyboard quad directly below any desktop composition
/// shape (flat quad or curved cylinder).
pub(crate) fn keyboard_below_desktop(
    shape: DesktopShape,
    keyboard_aspect: f32,
) -> (RigidPose, [f32; 2]) {
    match shape {
        DesktopShape::Quad { pose, size } => keyboard_below_quad(pose, size, keyboard_aspect),
        DesktopShape::Cylinder {
            pose,
            radius,
            central_angle,
            aspect_ratio,
        } => {
            let arc_w = (radius * central_angle).max(0.5);
            let height = (arc_w / aspect_ratio.max(0.25)).max(0.25);
            // The curved surface's centre sits at z = -radius in cylinder local space.
            let front_center = add(pose.position, rotate(pose.orientation, [0.0, 0.0, -radius]));
            keyboard_below_quad(
                RigidPose {
                    position: front_center,
                    orientation: pose.orientation,
                },
                [arc_w, height],
                keyboard_aspect,
            )
        }
    }
}

/// Quaternion of the rotation whose matrix columns are the orthonormal,
/// right-handed axes `x`, `y`, `z`.
pub(crate) fn from_axes(x: Vec3, y: Vec3, z: Vec3) -> Quat {
    let (m00, m11, m22) = (x[0], y[1], z[2]);
    let trace = m00 + m11 + m22;
    let q = if trace > 0.0 {
        let s = (trace + 1.0).sqrt() * 2.0;
        [
            (y[2] - z[1]) / s,
            (z[0] - x[2]) / s,
            (x[1] - y[0]) / s,
            0.25 * s,
        ]
    } else if m00 > m11 && m00 > m22 {
        let s = (1.0 + m00 - m11 - m22).sqrt() * 2.0;
        [
            0.25 * s,
            (y[0] + x[1]) / s,
            (z[0] + x[2]) / s,
            (y[2] - z[1]) / s,
        ]
    } else if m11 > m22 {
        let s = (1.0 + m11 - m00 - m22).sqrt() * 2.0;
        [
            (y[0] + x[1]) / s,
            0.25 * s,
            (z[1] + y[2]) / s,
            (z[0] - x[2]) / s,
        ]
    } else {
        let s = (1.0 + m22 - m00 - m11).sqrt() * 2.0;
        [
            (z[0] + x[2]) / s,
            (z[1] + y[2]) / s,
            0.25 * s,
            (x[1] - y[0]) / s,
        ]
    };
    let norm = (q[0] * q[0] + q[1] * q[1] + q[2] * q[2] + q[3] * q[3]).sqrt();
    [q[0] / norm, q[1] / norm, q[2] / norm, q[3] / norm]
}

/// Unit horizon direction in front of `orientation`, falling back cleanly
/// when looking straight up or down.
fn horizontal_forward(orientation: Quat) -> Vec3 {
    let forward = rotate(orientation, [0.0, 0.0, -1.0]);
    // Looking straight down, the top of the head points where the face is
    // turned; looking straight up, it points the other way.
    normalize([forward[0], 0.0, forward[2]])
        .or_else(|| {
            let up = scale(rotate(orientation, UP), -forward[1].signum());
            normalize([up[0], 0.0, up[2]])
        })
        .unwrap_or([0.0, 0.0, -1.0])
}

/// Gravity-aligned pose `distance` metres in front of `head` and `drop`
/// metres below eye level, facing the head.
pub(crate) fn place_in_front(head: RigidPose, distance: f32, drop: f32) -> RigidPose {
    let horizontal = horizontal_forward(head.orientation);
    // yaw_rotation(θ) maps -Z to (-sin θ, 0, -cos θ).
    let yaw = (-horizontal[0]).atan2(-horizontal[2]);
    RigidPose {
        position: add(
            add(head.position, scale(horizontal, distance)),
            [0.0, -drop, 0.0],
        ),
        orientation: yaw_rotation(yaw),
    }
}

/// Gaze pitch (20°) within which a recentred screen stays on the horizon:
/// glancing down at a controller while seated does not send it to the floor.
pub(crate) const GAZE_PITCH_DEADZONE_RAD: f32 = 20.0 * core::f32::consts::PI / 180.0;
/// Gaze pitch (35°) from which a recentred screen follows the gaze exactly,
/// e.g. lying on the back looking at the ceiling.
pub(crate) const GAZE_PITCH_FULL_RAD: f32 = 35.0 * core::f32::consts::PI / 180.0;

/// Unit direction from the head where a recentred screen goes: the gaze
/// flattened to the horizon while its pitch stays within
/// [`GAZE_PITCH_DEADZONE_RAD`], the gaze itself beyond
/// [`GAZE_PITCH_FULL_RAD`], and a smooth ramp in between.
pub(crate) fn gaze_direction(head: RigidPose) -> Vec3 {
    let forward = rotate(head.orientation, [0.0, 0.0, -1.0]);
    let horizontal = horizontal_forward(head.orientation);
    let pitch = forward[1].clamp(-1.0, 1.0).asin();
    let pitch = apply_roll_deadzone(pitch, GAZE_PITCH_DEADZONE_RAD, GAZE_PITCH_FULL_RAD);
    let (sin, cos) = pitch.sin_cos();
    normalize(add(scale(horizontal, cos), scale(UP, sin))).unwrap_or(horizontal)
}

/// Pose `distance` metres from `head` along [`gaze_direction`], facing the
/// head and `drop` metres down the screen's own -Y. Upright, it is exactly
/// [`place_in_front`] (also with a little head roll); lying down it lands
/// where the user looks, tilted with the head ([`screen_facing_head_with_roll`]).
pub(crate) fn place_in_gaze(head: RigidPose, distance: f32, drop: f32) -> RigidPose {
    let centre = add(head.position, scale(gaze_direction(head), distance));
    let orientation = screen_facing_head_with_roll(centre, head)
        .unwrap_or_else(|| place_in_front(head, distance, drop).orientation);
    let down = rotate(orientation, [0.0, -1.0, 0.0]);
    RigidPose {
        position: add(centre, scale(down, drop)),
        orientation,
    }
}

/// Where a ray meets a quad, in the quad's plane coordinates.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct QuadHit {
    /// Metres from the quad centre along its +X and +Y axes.
    pub local: [f32; 2],
    /// Metres from the ray origin.
    pub distance: f32,
    /// The point lies within the quad.
    pub inside: bool,
    pub point: Vec3,
}

/// Intersects the ray `origin + t·direction` with the front face of `quad`.
pub(crate) fn ray_hit_quad(
    origin: Vec3,
    direction: Vec3,
    quad: RigidPose,
    size: [f32; 2],
) -> Option<QuadHit> {
    let direction = normalize(direction)?;
    let normal = rotate(quad.orientation, [0.0, 0.0, 1.0]);
    let facing = dot(direction, normal);
    if facing > -1e-4 {
        return None; // parallel, or pointing at the back face
    }
    let distance = dot(sub(quad.position, origin), normal) / facing;
    if !(distance.is_finite() && distance > 0.0) {
        return None;
    }
    let point = add(origin, scale(direction, distance));
    let local = rotate(conjugate(quad.orientation), sub(point, quad.position));
    let inside = local[0].abs() <= size[0] * 0.5 && local[1].abs() <= size[1] * 0.5;
    Some(QuadHit {
        local: [local[0], local[1]],
        distance,
        inside,
        point,
    })
}

/// Where a ray meets the desktop composition layer (flat quad or curved cylinder).
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct DesktopHit {
    /// Normalized desktop coordinates `(u, v)` in `0.0..=1.0`, top-left origin.
    pub uv: [f32; 2],
    /// Metres from the ray origin.
    pub distance: f32,
    pub point: Vec3,
    pub normal: Vec3,
    /// Orientation of a cursor quad flush with the hit surface facing the user.
    pub orientation: Quat,
}

/// Intersects the ray `origin + t·direction` with `shape` (quad or cylinder).
pub(crate) fn ray_hit_desktop(
    origin: Vec3,
    direction: Vec3,
    shape: DesktopShape,
) -> Option<DesktopHit> {
    match shape {
        DesktopShape::Quad { pose, size } => {
            let hit = ray_hit_quad(origin, direction, pose, size).filter(|h| h.inside)?;
            let u = (hit.local[0] / size[0].max(1e-4) + 0.5).clamp(0.0, 1.0);
            let v = (0.5 - hit.local[1] / size[1].max(1e-4)).clamp(0.0, 1.0);
            let normal = rotate(pose.orientation, [0.0, 0.0, 1.0]);
            Some(DesktopHit {
                uv: [u, v],
                distance: hit.distance,
                point: hit.point,
                normal,
                orientation: pose.orientation,
            })
        }
        DesktopShape::Cylinder {
            pose,
            radius,
            central_angle,
            aspect_ratio,
        } => {
            if !(radius.is_finite()
                && radius > 1e-4
                && central_angle.is_finite()
                && central_angle > 1e-4
                && aspect_ratio.is_finite()
                && aspect_ratio > 1e-4)
            {
                return None;
            }
            let dir = normalize(direction)?;
            let inv = conjugate(pose.orientation);
            let o = rotate(inv, sub(origin, pose.position));
            let d = rotate(inv, dir);
            let a = d[0] * d[0] + d[2] * d[2];
            if a < 1e-8 {
                return None;
            }
            let b = 2.0 * (o[0] * d[0] + o[2] * d[2]);
            let c = o[0] * o[0] + o[2] * o[2] - radius * radius;
            let disc = b * b - 4.0 * a * c;
            if disc < 0.0 {
                return None;
            }
            let sqrt_disc = disc.sqrt();
            let roots = [(-b - sqrt_disc) / (2.0 * a), (-b + sqrt_disc) / (2.0 * a)];
            let height = (radius * central_angle) / aspect_ratio;
            for t in roots {
                if !(t.is_finite() && t > 0.0) {
                    continue;
                }
                let p = add(o, scale(d, t));
                // Inward normal of the concave cylinder surface.
                let n_local = [-p[0] / radius, 0.0, -p[2] / radius];
                if dot(d, n_local) >= -1e-4 {
                    continue;
                }
                let angle = p[0].atan2(-p[2]);
                if angle.abs() > central_angle * 0.5 || p[1].abs() > height * 0.5 {
                    continue;
                }
                let u = (angle / central_angle + 0.5).clamp(0.0, 1.0);
                let v = (0.5 - p[1] / height).clamp(0.0, 1.0);
                let point = add(pose.position, rotate(pose.orientation, p));
                let normal = rotate(pose.orientation, n_local);
                let orientation = mul_quat(pose.orientation, yaw_rotation(-angle));
                return Some(DesktopHit {
                    uv: [u, v],
                    distance: t,
                    point,
                    normal,
                    orientation,
                });
            }
            None
        }
    }
}

/// Panel pixel under a quad-local point (row 0 at the top edge).
pub(crate) fn local_to_pixel(local: [f32; 2], size: [f32; 2], pixels: [u32; 2]) -> [f32; 2] {
    [
        (local[0] / size[0] + 0.5) * pixels[0] as f32,
        (0.5 - local[1] / size[1]) * pixels[1] as f32,
    ]
}

/// Pose of a thin quad from `from` to `to` whose long axis (+Y, image row 0)
/// points at `to` and whose face turns towards `eye` as much as possible.
/// Returns the pose and the length.
pub(crate) fn beam_pose(from: Vec3, to: Vec3, eye: Vec3) -> Option<(RigidPose, f32)> {
    let along = sub(to, from);
    let len = length(along);
    let y = normalize(along)?;
    let center = scale(add(from, to), 0.5);
    let to_eye = sub(eye, center);
    let z = normalize(sub(to_eye, scale(y, dot(to_eye, y))))
        .or_else(|| normalize(cross(y, [1.0, 0.0, 0.0])))
        .or_else(|| normalize(cross(y, [0.0, 0.0, 1.0])))?;
    let x = cross(y, z);
    Some((
        RigidPose {
            position: center,
            orientation: from_axes(x, y, z),
        },
        len,
    ))
}

/// Pose at `position` facing `eye`, with +Y as close to world up as possible.
pub(crate) fn billboard(position: Vec3, eye: Vec3) -> Option<RigidPose> {
    let z = normalize(sub(eye, position))?;
    let x = normalize(cross(UP, z)).or_else(|| normalize(cross([0.0, 0.0, -1.0], z)))?;
    let y = cross(z, x);
    Some(RigidPose {
        position,
        orientation: from_axes(x, y, z),
    })
}

/// Head roll deadzone (25°): tilts smaller than this keep the grabbed screen
/// completely horizontal.
pub(crate) const GRAB_ROLL_DEADZONE_RAD: f32 = 25.0 * core::f32::consts::PI / 180.0;
/// Head roll angle (45°) at which the screen reaches full 1:1 head roll
/// alignment (e.g. lying on one side).
pub(crate) const GRAB_ROLL_FULL_RAD: f32 = 45.0 * core::f32::consts::PI / 180.0;

/// Applies a deadzone with smoothstep ramp so small head tilts keep `0.0`
/// (completely horizontal) while lying-down tilts smoothly follow head roll.
pub(crate) fn apply_roll_deadzone(roll: f32, deadzone_rad: f32, full_rad: f32) -> f32 {
    let abs_roll = roll.abs();
    if abs_roll <= deadzone_rad || !roll.is_finite() {
        return 0.0;
    }
    if abs_roll >= full_rad || full_rad <= deadzone_rad {
        return roll;
    }
    let t = (abs_roll - deadzone_rad) / (full_rad - deadzone_rad);
    let smooth = t * t * (3.0 - 2.0 * t);
    roll * smooth
}

/// Orientation of a grabbed screen at `screen_pos` facing `head.position`:
/// horizontally level while the head tilt stays within the deadzone, and
/// tilting smoothly with the user's head roll when lying down on their side
/// or looking up/down toward the zenith/nadir without gimbal flips.
pub(crate) fn screen_facing_head_with_roll(screen_pos: Vec3, head: RigidPose) -> Option<Quat> {
    let z = normalize(sub(head.position, screen_pos))?;
    let head_up = rotate(head.orientation, UP);
    let head_fwd = rotate(head.orientation, [0.0, 0.0, -1.0]);
    let up_proj = sub(UP, scale(head_fwd, dot(UP, head_fwd)));
    let up_proj_len = length(up_proj);

    // Compute world-leveled up rotated by deadzoned head roll when away from vertical gaze.
    // When looking straight up/down, keep world `UP` as the leveled reference; `zenith_factor`
    // below smoothly transitions to `head_up` whenever the screen itself nears zenith/nadir.
    let level_up = if up_proj_len > 1e-4 {
        let world_up_in_plane = scale(up_proj, 1.0 / up_proj_len);
        let head_right = rotate(head.orientation, [1.0, 0.0, 0.0]);
        let cos_r = dot(head_up, world_up_in_plane);
        let sin_r = dot(head_right, world_up_in_plane);
        let roll = sin_r.atan2(cos_r);
        let eff_roll = apply_roll_deadzone(roll, GRAB_ROLL_DEADZONE_RAD, GRAB_ROLL_FULL_RAD);
        if eff_roll.abs() < 1e-5 {
            UP
        } else {
            let world_right_in_plane = cross(head_fwd, world_up_in_plane);
            let (s, c) = eff_roll.sin_cos();
            normalize(sub(
                scale(world_up_in_plane, c),
                scale(world_right_in_plane, s),
            ))
            .unwrap_or(UP)
        }
    } else {
        UP
    };

    // Smoothly blend toward `head_up` as `z` approaches world zenith/nadir (|dot(z, UP)| -> 1),
    // preventing 180° flips when placing the screen overhead while lying down.
    let zenith_factor = ((dot(z, UP).abs() - 0.65) / 0.30).clamp(0.0, 1.0);
    let blend_smooth = zenith_factor * zenith_factor * (3.0 - 2.0 * zenith_factor);
    let desired_up = normalize(add(
        scale(level_up, 1.0 - blend_smooth),
        scale(head_up, blend_smooth),
    ))
    .unwrap_or(head_up);

    let x = normalize(cross(desired_up, z))
        .or_else(|| normalize(cross(head_up, z)))
        .or_else(|| normalize(cross([0.0, 0.0, -1.0], z)))
        .or_else(|| normalize(cross([1.0, 0.0, 0.0], z)))?;
    let y = cross(z, x);
    Some(from_axes(x, y, z))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn close(a: Vec3, b: Vec3) -> bool {
        (0..3).all(|i| (a[i] - b[i]).abs() < 1e-4)
    }

    fn head_looking(yaw: f32, position: Vec3) -> RigidPose {
        RigidPose {
            position,
            orientation: yaw_rotation(yaw),
        }
    }

    #[test]
    fn rotation_basics() {
        let quarter = yaw_rotation(core::f32::consts::FRAC_PI_2);
        // Turning left 90° maps forward (-Z) to -X.
        assert!(close(rotate(quarter, [0.0, 0.0, -1.0]), [-1.0, 0.0, 0.0]));
        assert!(close(
            rotate(conjugate(quarter), rotate(quarter, [0.3, -0.2, 0.9])),
            [0.3, -0.2, 0.9]
        ));
        let q = from_axes([0.0, 0.0, -1.0], [0.0, 1.0, 0.0], [1.0, 0.0, 0.0]);
        assert!(close(rotate(q, [1.0, 0.0, 0.0]), [0.0, 0.0, -1.0]));
        assert!(close(rotate(q, [0.0, 0.0, 1.0]), [1.0, 0.0, 0.0]));
    }

    #[test]
    fn from_axes_handles_every_branch() {
        let cases = [
            ([1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]),
            ([1.0, 0.0, 0.0], [0.0, -1.0, 0.0], [0.0, 0.0, -1.0]),
            ([-1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, -1.0]),
            ([-1.0, 0.0, 0.0], [0.0, -1.0, 0.0], [0.0, 0.0, 1.0]),
        ];
        for (x, y, z) in cases {
            let q = from_axes(x, y, z);
            assert!(close(rotate(q, [1.0, 0.0, 0.0]), x), "{x:?}");
            assert!(close(rotate(q, [0.0, 1.0, 0.0]), y), "{y:?}");
            assert!(close(rotate(q, [0.0, 0.0, 1.0]), z), "{z:?}");
        }
    }

    #[test]
    fn panel_appears_in_front_and_faces_the_head() {
        for yaw in [0.0_f32, 0.7, -2.0, 3.1] {
            let head = head_looking(yaw, [0.2, 1.6, -0.3]);
            let panel = place_in_front(head, 1.1, 0.1);
            let forward = rotate(head.orientation, [0.0, 0.0, -1.0]);
            let expected = add(add(head.position, scale(forward, 1.1)), [0.0, -0.1, 0.0]);
            assert!(close(panel.position, expected), "yaw {yaw}");
            let normal = rotate(panel.orientation, [0.0, 0.0, 1.0]);
            assert!(close(normal, scale(forward, -1.0)), "yaw {yaw}");
            assert!(close(rotate(panel.orientation, UP), UP));
        }
    }

    #[test]
    fn panel_placement_ignores_pitch() {
        let pitch_down = [(-0.4_f32).sin(), 0.0, 0.0, (-0.4_f32).cos()];
        let head = RigidPose {
            position: [0.0; 3],
            orientation: pitch_down,
        };
        let panel = place_in_front(head, 1.0, 0.0);
        assert!(close(panel.position, [0.0, 0.0, -1.0]));
        let half = -core::f32::consts::FRAC_PI_4;
        let straight_down = [half.sin(), 0.0, 0.0, half.cos()];
        let panel = place_in_front(
            RigidPose {
                position: [0.0; 3],
                orientation: straight_down,
            },
            1.0,
            0.0,
        );
        assert!(close(panel.position, [0.0, 0.0, -1.0]), "{panel:?}");
    }

    fn deg(degrees: f32) -> f32 {
        degrees.to_radians()
    }

    /// Head turned `yaw`, then pitched (+ looks up), then rolled (+ tilts
    /// the top of the head to the left).
    fn head_turned(yaw: f32, pitch: f32, roll: f32, position: Vec3) -> RigidPose {
        let half = roll * 0.5;
        let roll_q = [0.0, 0.0, half.sin(), half.cos()];
        RigidPose {
            position,
            orientation: mul_quat(mul_quat(yaw_rotation(yaw), pitch_rotation(pitch)), roll_q),
        }
    }

    fn same_pose(a: RigidPose, b: RigidPose) -> bool {
        close(a.position, b.position)
            && close(
                rotate(a.orientation, [1.0, 0.0, 0.0]),
                rotate(b.orientation, [1.0, 0.0, 0.0]),
            )
            && close(rotate(a.orientation, UP), rotate(b.orientation, UP))
    }

    #[test]
    fn gaze_placement_matches_the_horizon_placement_while_upright() {
        for yaw in [0.0_f32, 0.7, -2.0, 3.1] {
            for pitch in [-19.0_f32, -8.0, 0.0, 12.0, 19.5] {
                for roll in [-20.0_f32, 0.0, 15.0] {
                    let head = head_turned(yaw, deg(pitch), deg(roll), [0.2, 1.6, -0.3]);
                    let gaze = place_in_gaze(head, 1.1, 0.12);
                    let front = place_in_front(head, 1.1, 0.12);
                    assert!(
                        same_pose(gaze, front),
                        "yaw {yaw} pitch {pitch} roll {roll}: {gaze:?} vs {front:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn gaze_placement_puts_the_screen_on_the_ceiling_when_lying_on_the_back() {
        // Lying on the back: the face looks up (+Y), the top of the head
        // points toward -Z.
        let head = RigidPose {
            position: [0.0, 0.5, 0.0],
            orientation: from_axes([-1.0, 0.0, 0.0], [0.0, 0.0, -1.0], [0.0, -1.0, 0.0]),
        };
        let screen = place_in_gaze(head, 1.35, 0.08);
        // Above the eyes, nudged toward the chin (+Z) by the drop.
        assert!(
            close(screen.position, [0.0, 0.5 + 1.35, 0.08]),
            "{screen:?}"
        );
        // Faces down at the eyes, upright like the head.
        assert!(close(
            rotate(screen.orientation, [0.0, 0.0, 1.0]),
            [0.0, -1.0, 0.0]
        ));
        assert!(close(rotate(screen.orientation, UP), [0.0, 0.0, -1.0]));
        // Its centre is straight along the gaze.
        assert!(close(gaze_direction(head), UP));
    }

    #[test]
    fn gaze_placement_follows_the_gaze_beyond_the_ramp() {
        for pitch in [-80.0_f32, -40.0, 36.0, 60.0, 89.0] {
            let head = head_turned(0.4, deg(pitch), 0.0, [0.0, 1.0, 0.0]);
            let forward = rotate(head.orientation, [0.0, 0.0, -1.0]);
            assert!(close(gaze_direction(head), forward), "pitch {pitch}");
            let screen = place_in_gaze(head, 1.0, 0.0);
            assert!(
                close(screen.position, add(head.position, forward)),
                "pitch {pitch}"
            );
            let normal = rotate(screen.orientation, [0.0, 0.0, 1.0]);
            assert!(close(normal, scale(forward, -1.0)), "pitch {pitch}");
        }
    }

    #[test]
    fn gaze_placement_tilts_with_the_head_lying_on_the_side() {
        let head = head_turned(0.0, 0.0, deg(90.0), [0.0, 0.4, 0.0]);
        let screen = place_in_gaze(head, 1.0, 0.1);
        let head_up = rotate(head.orientation, UP);
        assert!(close(rotate(screen.orientation, UP), head_up), "{screen:?}");
        // The drop goes down the screen, toward the chin.
        let expected = add(add(head.position, [0.0, 0.0, -1.0]), scale(head_up, -0.1));
        assert!(close(screen.position, expected), "{screen:?}");
    }

    #[test]
    fn gaze_placement_is_continuous_from_floor_to_ceiling() {
        for yaw in [0.0_f32, 1.3] {
            for roll in [0.0_f32, deg(60.0)] {
                let mut last: Option<RigidPose> = None;
                let mut pitch = -90.0_f32;
                while pitch <= 90.0 {
                    let head = head_turned(yaw, deg(pitch), roll, [0.0, 1.0, 0.0]);
                    let screen = place_in_gaze(head, 1.35, 0.08);
                    assert!(
                        screen
                            .position
                            .iter()
                            .chain(&screen.orientation)
                            .all(|v| v.is_finite()),
                        "pitch {pitch}"
                    );
                    if let Some(last) = last {
                        let jump = length(sub(screen.position, last.position));
                        assert!(jump < 0.01, "yaw {yaw} roll {roll} pitch {pitch}: {jump} m");
                    }
                    last = Some(screen);
                    pitch += 0.1;
                }
            }
        }
    }

    #[test]
    fn laser_hits_map_to_panel_pixels() {
        let panel = place_in_front(head_looking(0.0, [0.0; 3]), 1.0, 0.0);
        let size = [1.0, 0.625];
        let hit = ray_hit_quad([0.0; 3], [0.0, 0.0, -1.0], panel, size).unwrap();
        assert!(hit.inside);
        assert!((hit.distance - 1.0).abs() < 1e-5);
        assert_eq!(local_to_pixel(hit.local, size, [1280, 800]), [640.0, 400.0]);
        // Aim at the top-left corner region.
        let hit = ray_hit_quad([0.0; 3], [-0.45, 0.3, -1.0], panel, size).unwrap();
        let pixel = local_to_pixel(hit.local, size, [1280, 800]);
        assert!(hit.inside);
        assert!(
            (pixel[0] - 64.0).abs() < 0.5 && (pixel[1] - 16.0).abs() < 0.5,
            "{pixel:?}"
        );
        // Outside, behind and away.
        assert!(
            !ray_hit_quad([0.0; 3], [0.8, 0.0, -1.0], panel, size)
                .unwrap()
                .inside
        );
        assert!(ray_hit_quad([0.0; 3], [0.0, 0.0, 1.0], panel, size).is_none());
        assert!(ray_hit_quad([0.0, 0.0, -2.0], [0.0, 0.0, 1.0], panel, size).is_none());
    }

    #[test]
    fn beam_spans_the_segment_and_faces_the_eye() {
        let (from, to, eye) = ([0.2, 1.0, -0.3], [0.0, 1.2, -1.3], [0.0, 1.6, 0.0]);
        let (pose, len) = beam_pose(from, to, eye).unwrap();
        assert!((len - length(sub(to, from))).abs() < 1e-5);
        let tip = add(
            pose.position,
            rotate(pose.orientation, [0.0, len * 0.5, 0.0]),
        );
        assert!(close(tip, to));
        let normal = rotate(pose.orientation, [0.0, 0.0, 1.0]);
        assert!(dot(normal, sub(eye, pose.position)) > 0.0);
        assert!(beam_pose(from, from, eye).is_none());
        // Eye exactly on the beam axis still yields a valid pose.
        assert!(beam_pose([0.0; 3], [0.0, 0.0, -1.0], [0.0, 0.0, 1.0]).is_some());
    }

    #[test]
    fn billboard_faces_the_eye_and_stays_upright() {
        let pose = billboard([0.3, 1.0, -0.5], [0.0, 1.6, 0.0]).unwrap();
        let normal = rotate(pose.orientation, [0.0, 0.0, 1.0]);
        assert!(close(
            normal,
            normalize(sub([0.0, 1.6, 0.0], [0.3, 1.0, -0.5])).unwrap()
        ));
        let x = rotate(pose.orientation, [1.0, 0.0, 0.0]);
        assert!(x[1].abs() < 1e-5, "x axis stays horizontal");
        assert!(
            billboard([0.0; 3], [0.0, 1.0, 0.0]).is_some(),
            "eye straight above"
        );
    }

    #[test]
    fn ray_hit_desktop_supports_curved_cylinder_and_flat_quad() {
        let anchor = RigidPose {
            position: [0.0, 1.6, 0.0],
            orientation: [0.0, 0.0, 0.0, 1.0],
        };
        let cylinder = DesktopShape::Cylinder {
            pose: anchor,
            radius: 1.5,
            central_angle: 1.2,
            aspect_ratio: 16.0 / 9.0,
        };
        // Straight ahead hits exact center (0.5, 0.5) at z = -1.5.
        let center = ray_hit_desktop([0.0, 1.6, 0.0], [0.0, 0.0, -1.0], cylinder).unwrap();
        assert!((center.uv[0] - 0.5).abs() < 1e-4 && (center.uv[1] - 0.5).abs() < 1e-4);
        assert!(close(center.point, [0.0, 1.6, -1.5]));
        // Aim right (+X) and slightly up (+Y) -> u > 0.5, v < 0.5.
        let right_up = ray_hit_desktop([0.0, 1.6, 0.0], [0.3, 0.15, -1.0], cylinder).unwrap();
        assert!(right_up.uv[0] > 0.5 && right_up.uv[0] < 1.0);
        assert!(right_up.uv[1] < 0.5 && right_up.uv[1] > 0.0);
        // Aim behind cylinder misses.
        assert!(ray_hit_desktop([0.0, 1.6, 0.0], [0.0, 0.0, 1.0], cylinder).is_none());

        let quad = DesktopShape::Quad {
            pose: RigidPose {
                position: [0.0, 1.6, -1.5],
                orientation: [0.0, 0.0, 0.0, 1.0],
            },
            size: [1.8, 1.0125],
        };
        let qhit = ray_hit_desktop([0.0, 1.6, 0.0], [0.0, 0.0, -1.0], quad).unwrap();
        assert!((qhit.uv[0] - 0.5).abs() < 1e-4 && (qhit.uv[1] - 0.5).abs() < 1e-4);
    }

    fn roll_quat(angle_rad: f32) -> Quat {
        // Roll about -Z (forward): positive angle tilts head left (right ear up, +Y toward -X).
        let half = angle_rad * 0.5;
        [0.0, 0.0, half.sin(), half.cos()]
    }

    #[test]
    fn grab_orientation_stays_horizontal_within_deadzone_and_tilts_when_lying_down() {
        let screen_pos = [0.0, 1.5, -1.4];
        // 1. Upright head: completely horizontal.
        let head_upright = RigidPose {
            position: [0.0, 1.6, 0.0],
            orientation: [0.0, 0.0, 0.0, 1.0],
        };
        let q0 = screen_facing_head_with_roll(screen_pos, head_upright).unwrap();
        assert!(rotate(q0, [1.0, 0.0, 0.0])[1].abs() < 1e-5);

        // 2. Slight head tilt (15° < 25° deadzone): still completely horizontal.
        let head_slight = RigidPose {
            position: [0.0, 1.6, 0.0],
            orientation: roll_quat(15.0_f32.to_radians()),
        };
        let q15 = screen_facing_head_with_roll(screen_pos, head_slight).unwrap();
        assert!(
            rotate(q15, [1.0, 0.0, 0.0])[1].abs() < 1e-5,
            "15° tilt must remain completely horizontal"
        );

        // 3. Lying on right side (-90° roll): screen +Y aligns with head +Y (+X).
        let head_right_side = RigidPose {
            position: [0.0, 1.6, 0.0],
            orientation: roll_quat(-90.0_f32.to_radians()),
        };
        let q_right = screen_facing_head_with_roll(screen_pos, head_right_side).unwrap();
        let screen_up = rotate(q_right, UP);
        let head_up = rotate(head_right_side.orientation, UP);
        assert!(
            dot(screen_up, head_up) > 0.99,
            "lying on right side: screen_up={screen_up:?}, head_up={head_up:?}"
        );

        // 4. Lying on left side (+90° roll): screen +Y aligns with head +Y (-X).
        let head_left_side = RigidPose {
            position: [0.0, 1.6, 0.0],
            orientation: roll_quat(90.0_f32.to_radians()),
        };
        let q_left = screen_facing_head_with_roll(screen_pos, head_left_side).unwrap();
        let screen_up_l = rotate(q_left, UP);
        let head_up_l = rotate(head_left_side.orientation, UP);
        assert!(
            dot(screen_up_l, head_up_l) > 0.99,
            "lying on left side: screen_up={screen_up_l:?}, head_up={head_up_l:?}"
        );

        // 5. Intermediate tilt (35°): smooth partial roll strictly between 0 and 35°.
        let eff = apply_roll_deadzone(
            35.0_f32.to_radians(),
            GRAB_ROLL_DEADZONE_RAD,
            GRAB_ROLL_FULL_RAD,
        );
        assert!(eff > 0.0 && eff < 35.0_f32.to_radians());
    }

    #[test]
    fn grab_orientation_overhead_zenith_has_no_nan_or_180_degree_flip() {
        // User lying on their back looking straight up (+Y) with top of head toward -Z.
        let half = core::f32::consts::FRAC_PI_4; // +90° pitch around +X maps -Z -> +Y, +Y -> +Z
        let head = RigidPose {
            position: [0.0, 0.5, 0.0],
            orientation: [half.sin(), 0.0, 0.0, half.cos()],
        };
        let mut prev_up: Option<Vec3> = None;
        for step in 0..=40 {
            let angle = (step as f32 / 40.0) * 1.5; // sweep from -Z toward +Y zenith
            let screen_pos = [0.0, 0.5 + 1.4 * angle.sin(), -1.4 * angle.cos()];
            let q = screen_facing_head_with_roll(screen_pos, head).expect("valid orientation");
            assert!(q.iter().all(|v| v.is_finite()), "NaN at step {step}: {q:?}");
            let up = rotate(q, UP);
            if let Some(prev) = prev_up {
                assert!(
                    dot(prev, up) > 0.90,
                    "discontinuous flip at step {step}: prev={prev:?}, up={up:?}"
                );
            }
            prev_up = Some(up);
        }
        // Directly overhead (exact zenith): still valid and aligned with head_up.
        let zenith = screen_facing_head_with_roll([0.0, 1.9, 0.0], head).expect("zenith");
        assert!(zenith.iter().all(|v| v.is_finite()));
        let head_up = rotate(head.orientation, UP);
        assert!(dot(rotate(zenith, UP), head_up) > 0.99);
    }

    #[test]
    fn keyboard_bubble_sits_below_left_corner_without_overlapping_keyboard() {
        // Flat quad (typical VR desktop size 1.4 × 0.7875 m).
        let screen_pose = RigidPose {
            position: [0.0, 1.5, -1.35],
            orientation: [0.0, 0.0, 0.0, 1.0],
        };
        let screen_size = [1.4, 1.4 * 9.0 / 16.0];
        let (kbd_pose, kbd_size) = keyboard_below_quad(screen_pose, screen_size, 3.0);
        let (bubble_pose, diameter) = keyboard_bubble_below_quad(screen_pose, screen_size);
        assert!((0.05..=0.09).contains(&diameter));
        // Below screen bottom edge and aligned with screen left edge.
        assert!(bubble_pose.position[1] < screen_pose.position[1] - screen_size[1] * 0.5);
        assert!(
            ((bubble_pose.position[0] - diameter * 0.5)
                - (screen_pose.position[0] - screen_size[0] * 0.5))
                .abs()
                < 1e-4
        );
        // Right edge of bubble stays strictly left of keyboard left edge.
        let bubble_right = bubble_pose.position[0] + diameter * 0.5;
        let kbd_left = kbd_pose.position[0] - kbd_size[0] * 0.5;
        assert!(
            bubble_right < kbd_left,
            "bubble right ({bubble_right}) overlaps keyboard left ({kbd_left})"
        );

        // Curved cylinder desktop (default 1.8 m arc at 1.5 m radius).
        let cylinder = DesktopShape::Cylinder {
            pose: RigidPose {
                position: [0.0, 1.6, 0.0],
                orientation: [0.0, 0.0, 0.0, 1.0],
            },
            radius: 1.5,
            central_angle: 1.2,
            aspect_ratio: 16.0 / 9.0,
        };
        let (cyl_kbd_pose, cyl_kbd_size) = keyboard_below_desktop(cylinder, 3.0);
        let (cyl_bubble_pose, cyl_d) = keyboard_bubble_below_desktop(cylinder);
        assert!((0.05..=0.09).contains(&cyl_d));
        // Bubble follows the left end of the curved arc (closer in Z than center -1.5 m).
        assert!(cyl_bubble_pose.position[0] < -0.7);
        assert!(cyl_bubble_pose.position[2] > -1.45, "{cyl_bubble_pose:?}");
        // Bubble faces inward toward the user (positive X component on its +Z normal).
        let normal = rotate(cyl_bubble_pose.orientation, [0.0, 0.0, 1.0]);
        assert!(normal[0] > 0.3 && normal[2] > 0.5, "{normal:?}");
        // Does not overlap the cylinder keyboard.
        let cyl_kbd_left = cyl_kbd_pose.position[0] - cyl_kbd_size[0] * 0.5;
        assert!(cyl_bubble_pose.position[0] + cyl_d * 0.5 < cyl_kbd_left);

        // Disc hit test clips the corners of the bounding square.
        let hit_center = ray_hit_disc(
            [
                bubble_pose.position[0],
                bubble_pose.position[1],
                bubble_pose.position[2] + 0.5,
            ],
            [0.0, 0.0, -1.0],
            bubble_pose,
            diameter,
        );
        assert!(hit_center.is_some());
        // Corner of bounding square (`dx = 0.45*d, dy = 0.45*d` -> r = 0.636*d > 0.5*d) misses.
        let corner_offset = rotate(
            bubble_pose.orientation,
            [diameter * 0.45, diameter * 0.45, 0.0],
        );
        let corner_world = add(bubble_pose.position, corner_offset);
        let hit_corner = ray_hit_disc(
            [corner_world[0], corner_world[1], corner_world[2] + 0.5],
            [0.0, 0.0, -1.0],
            bubble_pose,
            diameter,
        );
        assert!(
            hit_corner.is_none(),
            "square corner outside circle must miss"
        );
    }

    #[test]
    fn angle_between_handles_zero_tiny_right_and_opposite_angles() {
        let forward = [0.0, 0.0, -1.0];
        assert_eq!(angle_between(forward, forward), 0.0);

        let tiny = 0.05_f32.to_radians();
        let tiny_vec = [tiny.sin(), 0.0, -tiny.cos()];
        let got_tiny = angle_between(forward, tiny_vec).to_degrees();
        assert!((got_tiny - 0.05).abs() < 1e-3, "got {got_tiny}");

        let right = [1.0, 0.0, 0.0];
        assert!((angle_between(forward, right) - core::f32::consts::FRAC_PI_2).abs() < 1e-5);

        let opposite = [0.0, 0.0, 1.0];
        assert!((angle_between(forward, opposite) - core::f32::consts::PI).abs() < 1e-5);
    }
}
