//! Pure-Rust spatial math converting SnailXR tracking into OpenVR matrices & poses.

use snail_core::{Pose, PoseSample};

use crate::abi::{
    EVREye, Eye_Left, HmdMatrix34_t, HmdMatrix44_t, HmdVector3_t, TrackedDevicePose_t,
    TrackingResult_Fallback_RotationOnly, TrackingResult_Running_OK,
    TrackingResult_Running_OutOfRange, TrackingResult_Uninitialized,
};

pub const fn identity_matrix34() -> HmdMatrix34_t {
    HmdMatrix34_t {
        m: [
            [1.0, 0.0, 0.0, 0.0],
            [0.0, 1.0, 0.0, 0.0],
            [0.0, 0.0, 1.0, 0.0],
        ],
    }
}

/// Converts unit quaternion `[x, y, z, w]` and `[px, py, pz]` to row-major `HmdMatrix34_t`.
pub fn pose_to_matrix34(pose: &Pose) -> HmdMatrix34_t {
    let [x, y, z, w] = pose.orientation;
    let [px, py, pz] = pose.position;
    let norm = (x * x + y * y + z * z + w * w).sqrt();
    if !norm.is_finite() || norm < 1e-6 || !pose.is_finite() {
        return identity_matrix34();
    }
    let (x, y, z, w) = (x / norm, y / norm, z / norm, w / norm);
    let xx = x * x;
    let yy = y * y;
    let zz = z * z;
    let xy = x * y;
    let xz = x * z;
    let yz = y * z;
    let wx = w * x;
    let wy = w * y;
    let wz = w * z;

    HmdMatrix34_t {
        m: [
            [1.0 - 2.0 * (yy + zz), 2.0 * (xy - wz), 2.0 * (xz + wy), px],
            [2.0 * (xy + wz), 1.0 - 2.0 * (xx + zz), 2.0 * (yz - wx), py],
            [2.0 * (xz - wy), 2.0 * (yz + wx), 1.0 - 2.0 * (xx + yy), pz],
        ],
    }
}

pub fn sample_to_tracked_pose(
    sample: Option<PoseSample>,
    connected: bool,
    seated_y_offset: f32,
) -> TrackedDevicePose_t {
    sample_to_tracked_pose_with_fallback(sample, connected, seated_y_offset, None)
}

/// Converts a SnailXR [`PoseSample`] into an OpenVR [`TrackedDevicePose_t`].
///
/// When `fallback_position` is provided and the headset reports a valid
/// orientation without a valid 6DoF position (e.g. Quest 3S falling back to
/// 3DoF in a dark room), the live orientation is preserved at
/// `fallback_position` instead of snapping to identity (`OutOfRange`).
pub fn sample_to_tracked_pose_with_fallback(
    sample: Option<PoseSample>,
    connected: bool,
    seated_y_offset: f32,
    fallback_position: Option<[f32; 3]>,
) -> TrackedDevicePose_t {
    let Some(sample) = sample else {
        return TrackedDevicePose_t {
            mDeviceToAbsoluteTracking: identity_matrix34(),
            vVelocity: HmdVector3_t::default(),
            vAngularVelocity: HmdVector3_t::default(),
            eTrackingResult: TrackingResult_Uninitialized,
            bPoseIsValid: false,
            bDeviceIsConnected: connected,
        };
    };

    let orientation_valid = connected
        && sample.validity.orientation.is_valid()
        && sample.pose.orientation.iter().all(|v| v.is_finite())
        && sample.pose.has_normalized_orientation(0.02);
    let position_valid =
        sample.validity.position.is_valid() && sample.pose.position.iter().all(|v| v.is_finite());

    let (valid, pose, linear_vel_ok) = if orientation_valid && position_valid {
        let mut pose = sample.pose;
        pose.position[1] += seated_y_offset;
        (true, pose, sample.validity.linear_velocity_valid)
    } else if orientation_valid {
        if let Some(mut fallback) = fallback_position.filter(|p| p.iter().all(|v| v.is_finite())) {
            fallback[1] += seated_y_offset;
            let pose = Pose {
                orientation: sample.pose.orientation,
                position: fallback,
                linear_velocity: [0.0; 3],
                angular_velocity: sample.pose.angular_velocity,
            };
            (true, pose, false)
        } else {
            (false, sample.pose, false)
        }
    } else {
        (false, sample.pose, false)
    };

    TrackedDevicePose_t {
        mDeviceToAbsoluteTracking: if valid {
            pose_to_matrix34(&pose)
        } else {
            identity_matrix34()
        },
        vVelocity: if valid && linear_vel_ok && pose.linear_velocity.iter().all(|v| v.is_finite()) {
            HmdVector3_t {
                v: pose.linear_velocity,
            }
        } else {
            HmdVector3_t::default()
        },
        vAngularVelocity: if valid
            && sample.validity.angular_velocity_valid
            && pose.angular_velocity.iter().all(|v| v.is_finite())
        {
            HmdVector3_t {
                v: pose.angular_velocity,
            }
        } else {
            HmdVector3_t::default()
        },
        // MB-4: a controller the server has held for more than 2 s keeps its
        // pose valid (so games do not drop the hand) but says it is only
        // approximately where the user is: SteamVR's rotation-only fallback.
        eTrackingResult: if valid && position_valid && sample.is_long_hold() {
            TrackingResult_Fallback_RotationOnly
        } else if valid {
            TrackingResult_Running_OK
        } else {
            TrackingResult_Running_OutOfRange
        },
        bPoseIsValid: valid,
        bDeviceIsConnected: connected,
    }
}

pub fn eye_to_head_transform(eye: EVREye, ipd_meters: f32) -> HmdMatrix34_t {
    let half = if ipd_meters.is_finite() {
        ipd_meters.clamp(0.04, 0.09) * 0.5
    } else {
        0.0315
    };
    let dx = if eye == Eye_Left { -half } else { half };
    HmdMatrix34_t {
        m: [
            [1.0, 0.0, 0.0, dx],
            [0.0, 1.0, 0.0, 0.0],
            [0.0, 0.0, 1.0, 0.0],
        ],
    }
}

/// Converts OpenXR `[left, right, up, down]` FOV radians to OpenVR `GetProjectionRaw`
/// `(pfLeft, pfRight, pfTop, pfBottom)` matching Valve `ComposeProjection`.
pub fn fov_to_raw_tangents(fov_rad: [f32; 4]) -> (f32, f32, f32, f32) {
    let left = fov_rad[0].tan();
    let right = fov_rad[1].tan();
    let top = fov_rad[3].tan(); // down < 0
    let bottom = fov_rad[2].tan(); // up > 0
    (left, right, top, bottom)
}

pub fn compose_projection(
    left: f32,
    right: f32,
    top: f32,
    bottom: f32,
    near_z: f32,
    far_z: f32,
) -> HmdMatrix44_t {
    let idx = 1.0 / (right - left);
    let idy = 1.0 / (bottom - top);
    let idz = 1.0 / (far_z - near_z);
    let sx = right + left;
    let sy = bottom + top;
    HmdMatrix44_t {
        m: [
            [2.0 * idx, 0.0, sx * idx, 0.0],
            [0.0, 2.0 * idy, sy * idy, 0.0],
            [0.0, 0.0, -far_z * idz, -far_z * near_z * idz],
            [0.0, 0.0, -1.0, 0.0],
        ],
    }
}

pub fn mul_mat34(a: &HmdMatrix34_t, b: &HmdMatrix34_t) -> HmdMatrix34_t {
    let mut out = [[0.0_f32; 4]; 3];
    for (r, out_row) in out.iter_mut().enumerate() {
        for (c, cell) in out_row.iter_mut().enumerate() {
            let mut sum = a.m[r][0] * b.m[0][c] + a.m[r][1] * b.m[1][c] + a.m[r][2] * b.m[2][c];
            if c == 3 {
                sum += a.m[r][3];
            }
            *cell = sum;
        }
    }
    HmdMatrix34_t { m: out }
}

pub fn rot_vec(m: &HmdMatrix34_t, v: HmdVector3_t) -> HmdVector3_t {
    HmdVector3_t {
        v: [
            m.m[0][0] * v.v[0] + m.m[0][1] * v.v[1] + m.m[0][2] * v.v[2],
            m.m[1][0] * v.v[0] + m.m[1][1] * v.v[1] + m.m[1][2] * v.v[2],
            m.m[2][0] * v.v[0] + m.m[2][1] * v.v[1] + m.m[2][2] * v.v[2],
        ],
    }
}

/// Inverse of a rigid transform (orthonormal rotation + translation).
pub fn rigid_inverse(m: &HmdMatrix34_t) -> HmdMatrix34_t {
    let r = &m.m;
    let t = [r[0][3], r[1][3], r[2][3]];
    let mut out = [[0.0_f32; 4]; 3];
    for (i, row) in out.iter_mut().enumerate() {
        // Rotation part is the transpose.
        row[0] = r[0][i];
        row[1] = r[1][i];
        row[2] = r[2][i];
        row[3] = -(r[0][i] * t[0] + r[1][i] * t[1] + r[2][i] * t[2]);
    }
    HmdMatrix34_t { m: out }
}

/// Debug-only trim applied on top of the exact controller geometry, in the raw frame:
/// `T(offset) · Ry(yaw) · Rx(pitch) · Rz(roll)`. `yaw`, `roll` and `offset[0]` are mirrored for
/// the right hand so one set of values affects both hands symmetrically. All zeros (the
/// default) is the identity. Non-finite inputs count as zero; angles clamp to `±180°` and
/// offsets to `±0.25 m`.
pub fn controller_trim_transform(
    is_right: bool,
    euler_deg: [f32; 3],
    offset_m: [f32; 3],
) -> HmdMatrix34_t {
    let sign = if is_right { -1.0_f32 } else { 1.0_f32 };
    let finite = |v: f32, limit: f32| {
        if v.is_finite() {
            v.clamp(-limit, limit)
        } else {
            0.0
        }
    };
    let pitch = finite(euler_deg[0], 180.0).to_radians();
    let yaw = (finite(euler_deg[1], 180.0) * sign).to_radians();
    let roll = (finite(euler_deg[2], 180.0) * sign).to_radians();
    let tx = finite(offset_m[0], 0.25) * sign;
    let ty = finite(offset_m[1], 0.25);
    let tz = finite(offset_m[2], 0.25);

    let (sx, cx) = pitch.sin_cos();
    let (sy, cy) = yaw.sin_cos();
    let (sz, cz) = roll.sin_cos();

    // Intrinsic Y * X * Z rotation matrix.
    HmdMatrix34_t {
        m: [
            [cy * cz + sy * sx * sz, -cy * sz + sy * sx * cz, sy * cx, tx],
            [cx * sz, cx * cz, -sx, ty],
            [-sy * cz + cy * sx * sz, sy * sz + cy * sx * cz, cy * cx, tz],
        ],
    }
}

/// Moves a tracked device to a rigidly attached local frame (`T_world · T_local`).
///
/// Angular velocity is shared by every point of a rigid body. Linear velocity is carried to
/// the new origin with the lever arm: `v' = v + ω × (R_world · t_local)`. Both velocities are
/// in world (tracking) space, as OpenXR `xrLocateSpace` velocities relative to the reference
/// space are.
pub fn apply_local_pose_transform(
    mut src: TrackedDevicePose_t,
    local_xf: &HmdMatrix34_t,
) -> TrackedDevicePose_t {
    if src.bPoseIsValid {
        let lever = rot_vec(
            &src.mDeviceToAbsoluteTracking,
            HmdVector3_t {
                v: [local_xf.m[0][3], local_xf.m[1][3], local_xf.m[2][3]],
            },
        )
        .v;
        let w = src.vAngularVelocity.v;
        let v = &mut src.vVelocity.v;
        v[0] += w[1] * lever[2] - w[2] * lever[1];
        v[1] += w[2] * lever[0] - w[0] * lever[2];
        v[2] += w[0] * lever[1] - w[1] * lever[0];
        src.mDeviceToAbsoluteTracking = mul_mat34(&src.mDeviceToAbsoluteTracking, local_xf);
    }
    src
}

pub fn apply_transform_pose(src: &TrackedDevicePose_t, xf: &HmdMatrix34_t) -> TrackedDevicePose_t {
    TrackedDevicePose_t {
        mDeviceToAbsoluteTracking: mul_mat34(xf, &src.mDeviceToAbsoluteTracking),
        vVelocity: rot_vec(xf, src.vVelocity),
        vAngularVelocity: rot_vec(xf, src.vAngularVelocity),
        eTrackingResult: src.eTrackingResult,
        bPoseIsValid: src.bPoseIsValid,
        bDeviceIsConnected: src.bDeviceIsConnected,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use snail_core::{PoseComponentState, PoseValidity};

    #[test]
    fn projection_maps_eye_frustum_edges_to_ndc_unit_cube() {
        let fov = [-0.90_f32, 0.78, 0.84, -0.88];
        let (l, r, t, b) = fov_to_raw_tangents(fov);
        let p = compose_projection(l, r, t, b, 0.1, 100.0);

        let proj = |vx: f32, vy: f32, vz: f32| -> (f32, f32, f32) {
            let cx = p.m[0][0] * vx + p.m[0][2] * vz;
            let cy = p.m[1][1] * vy + p.m[1][2] * vz;
            let cz = p.m[2][2] * vz + p.m[2][3];
            let cw = p.m[3][2] * vz;
            (cx / cw, cy / cw, cz / cw)
        };
        let (xr, yr, _) = proj(fov[1].tan(), fov[2].tan(), -1.0);
        assert!((xr - 1.0).abs() < 1e-5);
        assert!((yr - 1.0).abs() < 1e-5);
        let (xl, yl, _) = proj(fov[0].tan(), fov[3].tan(), -1.0);
        assert!((xl + 1.0).abs() < 1e-5);
        assert!((yl + 1.0).abs() < 1e-5);
        let (_, _, zn) = proj(0.0, 0.0, -0.1);
        assert!((zn - 0.0).abs() < 1e-5);
    }

    #[test]
    fn invalid_pose_sample_fails_closed() {
        let mut bad = PoseSample {
            pose: Pose::IDENTITY,
            validity: PoseValidity {
                position: PoseComponentState::Tracked,
                orientation: PoseComponentState::Invalid,
                linear_velocity_valid: false,
                angular_velocity_valid: false,
            },
            predicted: false,
        };
        assert!(!sample_to_tracked_pose(Some(bad), true, 0.0).bPoseIsValid);
        bad.validity.orientation = PoseComponentState::Tracked;
        bad.pose.position[0] = f32::NAN;
        assert!(!sample_to_tracked_pose(Some(bad), true, 0.0).bPoseIsValid);
    }

    #[test]
    fn orientation_only_sample_degrades_to_3dof_with_fallback_position() {
        let yaw_90 = std::f32::consts::FRAC_PI_4;
        let sample = PoseSample {
            pose: Pose {
                orientation: [0.0, yaw_90.sin(), 0.0, yaw_90.cos()],
                position: [f32::NAN, f32::NAN, f32::NAN],
                linear_velocity: [1.0, 2.0, 3.0],
                angular_velocity: [0.1, 0.2, 0.3],
            },
            validity: PoseValidity {
                position: PoseComponentState::Invalid,
                orientation: PoseComponentState::Tracked,
                linear_velocity_valid: true,
                angular_velocity_valid: true,
            },
            predicted: false,
        };
        let fallback = [0.25, 1.60, -0.5];
        let pose = sample_to_tracked_pose_with_fallback(Some(sample), true, 0.0, Some(fallback));
        assert!(pose.bPoseIsValid);
        assert!(pose.bDeviceIsConnected);
        assert_eq!(pose.eTrackingResult, TrackingResult_Running_OK);
        // Position comes from cached fallback, rotation from live orientation, linear velocity zeroed.
        assert!((pose.mDeviceToAbsoluteTracking.m[0][3] - 0.25).abs() < 1e-5);
        assert!((pose.mDeviceToAbsoluteTracking.m[1][3] - 1.60).abs() < 1e-5);
        assert!((pose.mDeviceToAbsoluteTracking.m[2][3] - (-0.5)).abs() < 1e-5);
        // 90 deg yaw rotates +X toward -Z (m[0][0] ~= 0, m[0][2] ~= 1).
        assert!(pose.mDeviceToAbsoluteTracking.m[0][0].abs() < 1e-5);
        assert!((pose.mDeviceToAbsoluteTracking.m[0][2] - 1.0).abs() < 1e-5);
        assert_eq!(pose.vVelocity.v, [0.0, 0.0, 0.0]);
        assert!((pose.vAngularVelocity.v[1] - 0.2).abs() < 1e-5);

        // Seated offset shifts fallback Y as expected.
        let seated =
            sample_to_tracked_pose_with_fallback(Some(sample), true, -1.60, Some(fallback));
        assert!(seated.bPoseIsValid);
        assert!(seated.mDeviceToAbsoluteTracking.m[1][3].abs() < 1e-5);
    }

    #[test]
    fn long_hold_marker_reports_rotation_only_with_a_valid_pose_and_zero_velocity() {
        let mut held = PoseSample {
            pose: Pose {
                orientation: [0.0, 0.0, 0.0, 1.0],
                position: [0.3, 1.2, -0.4],
                linear_velocity: [9.0, 9.0, 9.0],
                angular_velocity: [1.0, 1.0, 1.0],
            },
            validity: PoseValidity {
                position: PoseComponentState::Tracked,
                orientation: PoseComponentState::Tracked,
                linear_velocity_valid: true,
                angular_velocity_valid: true,
            },
            predicted: false,
        };
        // Live data and a plain hold stay Running_OK.
        let live = sample_to_tracked_pose(Some(held), true, 0.0);
        assert_eq!(live.eTrackingResult, TrackingResult_Running_OK);
        held.validity.position = PoseComponentState::Valid;
        held.validity.linear_velocity_valid = false;
        held.validity.angular_velocity_valid = false;
        let plain = sample_to_tracked_pose(Some(held), true, 0.0);
        assert_eq!(plain.eTrackingResult, TrackingResult_Running_OK);

        held.mark_long_hold();
        let pose = sample_to_tracked_pose(Some(held), true, 0.0);
        assert!(pose.bPoseIsValid);
        assert!(pose.bDeviceIsConnected);
        assert_eq!(pose.eTrackingResult, TrackingResult_Fallback_RotationOnly);
        assert_eq!(pose.vVelocity.v, [0.0; 3]);
        assert_eq!(pose.vAngularVelocity.v, [0.0; 3]);
        assert!((pose.mDeviceToAbsoluteTracking.m[0][3] - 0.3).abs() < 1e-5);
        assert!((pose.mDeviceToAbsoluteTracking.m[2][3] + 0.4).abs() < 1e-5);

        // Disconnected controllers are still invalid, whatever the marker says.
        let gone = sample_to_tracked_pose(Some(held), false, 0.0);
        assert!(!gone.bPoseIsValid);
        assert_eq!(gone.eTrackingResult, TrackingResult_Running_OutOfRange);
    }

    fn tracked_sample(
        orientation: [f32; 4],
        position: [f32; 3],
        lin: [f32; 3],
        ang: [f32; 3],
    ) -> PoseSample {
        PoseSample {
            pose: Pose {
                orientation,
                position,
                linear_velocity: lin,
                angular_velocity: ang,
            },
            validity: PoseValidity {
                position: PoseComponentState::Tracked,
                orientation: PoseComponentState::Tracked,
                linear_velocity_valid: true,
                angular_velocity_valid: true,
            },
            predicted: false,
        }
    }

    #[test]
    fn rigid_inverse_undoes_transform() {
        let xf = controller_trim_transform(false, [-20.0, 30.0, 10.0], [0.01, -0.02, 0.03]);
        let id = mul_mat34(&xf, &rigid_inverse(&xf));
        let id2 = mul_mat34(&rigid_inverse(&xf), &xf);
        for r in 0..3 {
            for c in 0..4 {
                let e = if r == c { 1.0 } else { 0.0 };
                assert!((id.m[r][c] - e).abs() < 1e-6);
                assert!((id2.m[r][c] - e).abs() < 1e-6);
            }
        }
    }

    #[test]
    fn controller_trim_defaults_to_identity_and_mirrors() {
        for is_right in [false, true] {
            let xf = controller_trim_transform(is_right, [0.0; 3], [0.0; 3]);
            assert_eq!(xf, identity_matrix34());
            let nan = controller_trim_transform(is_right, [f32::NAN; 3], [f32::NAN; 3]);
            assert_eq!(nan, identity_matrix34());
        }
        let left = controller_trim_transform(false, [-38.0, 5.0, 10.0], [0.01, -0.02, -0.03]);
        let right = controller_trim_transform(true, [-38.0, 5.0, 10.0], [0.01, -0.02, -0.03]);
        assert!((left.m[0][3] + right.m[0][3]).abs() < 1e-6);
        assert!((left.m[1][3] - right.m[1][3]).abs() < 1e-6);
        assert!((left.m[2][3] - right.m[2][3]).abs() < 1e-6);
        assert!((left.m[0][2] + right.m[0][2]).abs() < 1e-6);
        assert!((left.m[1][2] - right.m[1][2]).abs() < 1e-6);
    }

    #[test]
    fn local_transform_moves_pose_and_carries_velocity_with_lever_arm() {
        // Grip rotated 90° about +Y (local -Z points to world -X), spinning about world +Y.
        let h = std::f32::consts::FRAC_PI_4;
        let sample = tracked_sample(
            [0.0, h.sin(), 0.0, h.cos()],
            [0.2, 1.1, -0.35],
            [0.5, 0.0, 0.0],
            [0.0, 2.0, 0.0],
        );
        let grip = sample_to_tracked_pose(Some(sample), true, 0.0);
        // Raw origin 0.1 m along grip -Z.
        let mut local = identity_matrix34();
        local.m[2][3] = -0.1;
        let raw = apply_local_pose_transform(grip, &local);
        let m = raw.mDeviceToAbsoluteTracking.m;
        // Local -Z = world -X, so the origin moves 0.1 m toward -X.
        assert!((m[0][3] - 0.1).abs() < 1e-5);
        assert!((m[1][3] - 1.1).abs() < 1e-5);
        assert!((m[2][3] + 0.35).abs() < 1e-5);
        // ω × r = [0,2,0] × [-0.1,0,0] = [0,0,0.2].
        let v = raw.vVelocity.v;
        assert!((v[0] - 0.5).abs() < 1e-5 && v[1].abs() < 1e-5 && (v[2] - 0.2).abs() < 1e-5);
        assert_eq!(raw.vAngularVelocity.v, [0.0, 2.0, 0.0]);

        // Invalid poses are passed through untouched.
        let mut invalid = grip;
        invalid.bPoseIsValid = false;
        let out = apply_local_pose_transform(invalid, &local);
        assert_eq!(
            out.mDeviceToAbsoluteTracking,
            invalid.mDeviceToAbsoluteTracking
        );
        assert_eq!(out.vVelocity.v, invalid.vVelocity.v);
    }

    /// Full pipeline check: a grip pose converted to raw, then moved by the `openxr_aim`
    /// component, lands exactly on the aim pose Meta reports for that grip.
    #[test]
    fn grip_to_raw_then_aim_component_reproduces_runtime_aim() {
        use crate::actions_json::HandSide;
        use crate::touch_geometry::{aim_in_grip, grip_to_raw, hand};
        let q = {
            // Arbitrary orientation: 35° about a skewed axis.
            let axis = [0.3_f32, -0.8, 0.52];
            let n = (axis[0] * axis[0] + axis[1] * axis[1] + axis[2] * axis[2]).sqrt();
            let (s, c) = (35.0_f32.to_radians() * 0.5).sin_cos();
            [axis[0] / n * s, axis[1] / n * s, axis[2] / n * s, c]
        };
        for side in [HandSide::Left, HandSide::Right] {
            let grip = sample_to_tracked_pose(
                Some(tracked_sample(q, [0.1, 1.2, -0.3], [0.0; 3], [0.0; 3])),
                true,
                0.0,
            );
            let raw = apply_local_pose_transform(grip, &grip_to_raw(side));
            let aim_from_raw = mul_mat34(
                &raw.mDeviceToAbsoluteTracking,
                &hand(side).openxr_aim.in_raw(),
            );
            let aim_runtime = mul_mat34(&grip.mDeviceToAbsoluteTracking, &aim_in_grip(side));
            for r in 0..3 {
                for c in 0..4 {
                    assert!((aim_from_raw.m[r][c] - aim_runtime.m[r][c]).abs() < 1e-5);
                }
            }
        }
    }
}
