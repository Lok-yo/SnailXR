//! Pure, all-or-nothing stereo head-pose transform math.
//!
//! The callback reaches this function only after its clock, source, space,
//! session and freshness gates succeed. Both outputs are prepared before commit.

use snail_core::{Pose, PoseSample};

use openxr_sys as xr;

const QUATERNION_TOLERANCE: f64 = 0.02;
const MIN_QUATERNION_NORM_SQUARED: f64 = 1.0e-12;

#[derive(Clone, Copy, Debug)]
struct Transform {
    position: [f64; 3],
    /// Quaternion `[x, y, z, w]`.
    orientation: [f64; 4],
}

/// Applies one remote cyclopean head pose to a pair of runtime eye poses.
///
/// The returned eyes are both transformed by the same rigid delta, preserving
/// their relative stereo offset and cant. `None` means the caller must leave
/// both downstream eye poses untouched.
pub(crate) fn transform_stereo_eyes(
    runtime_eyes: [xr::Posef; 2],
    remote_head: PoseSample,
) -> Option<[xr::Posef; 2]> {
    if !remote_head.validity.position.is_valid()
        || !remote_head.validity.orientation.is_valid()
        || !remote_head.pose.is_finite()
    {
        return None;
    }

    let remote = from_core_pose(remote_head.pose)?;
    let eyes = [
        from_xr_pose(runtime_eyes[0])?,
        from_xr_pose(runtime_eyes[1])?,
    ];
    let runtime_center = midpoint(eyes[0], eyes[1])?;
    let delta = compose(remote, inverse(runtime_center)?)?;

    Some([
        to_xr_pose(compose(delta, eyes[0])?)?,
        to_xr_pose(compose(delta, eyes[1])?)?,
    ])
}

pub(crate) fn is_valid_xr_pose(pose: xr::Posef) -> bool {
    from_xr_pose(pose).is_some()
}

fn from_xr_pose(pose: xr::Posef) -> Option<Transform> {
    from_components(
        [pose.position.x, pose.position.y, pose.position.z],
        [
            pose.orientation.x,
            pose.orientation.y,
            pose.orientation.z,
            pose.orientation.w,
        ],
    )
}

fn from_core_pose(pose: Pose) -> Option<Transform> {
    from_components(pose.position, pose.orientation)
}

fn from_components(position: [f32; 3], orientation: [f32; 4]) -> Option<Transform> {
    if !position
        .iter()
        .chain(&orientation)
        .all(|value| value.is_finite())
    {
        return None;
    }
    let position = position.map(f64::from);
    let orientation = orientation.map(f64::from);
    let norm_squared = dot(orientation, orientation);
    if !norm_squared.is_finite() || (norm_squared - 1.0).abs() > QUATERNION_TOLERANCE {
        return None;
    }
    let orientation = normalize_quaternion(orientation)?;
    Some(Transform {
        position,
        orientation,
    })
}

fn midpoint(left: Transform, right: Transform) -> Option<Transform> {
    let position = [
        (left.position[0] + right.position[0]) * 0.5,
        (left.position[1] + right.position[1]) * 0.5,
        (left.position[2] + right.position[2]) * 0.5,
    ];

    let mut right_orientation = right.orientation;
    if dot(left.orientation, right_orientation) < 0.0 {
        right_orientation = right_orientation.map(|value| -value);
    }
    let orientation = normalize_quaternion([
        left.orientation[0] + right_orientation[0],
        left.orientation[1] + right_orientation[1],
        left.orientation[2] + right_orientation[2],
        left.orientation[3] + right_orientation[3],
    ])?;

    Some(Transform {
        position,
        orientation,
    })
}

fn compose(left: Transform, right: Transform) -> Option<Transform> {
    let orientation = normalize_quaternion(multiply(left.orientation, right.orientation))?;
    let rotated_position = rotate(left.orientation, right.position);
    let position = [
        left.position[0] + rotated_position[0],
        left.position[1] + rotated_position[1],
        left.position[2] + rotated_position[2],
    ];
    position
        .iter()
        .all(|value| value.is_finite())
        .then_some(Transform {
            position,
            orientation,
        })
}

fn inverse(transform: Transform) -> Option<Transform> {
    let orientation = conjugate(transform.orientation);
    let position = rotate(
        orientation,
        [
            -transform.position[0],
            -transform.position[1],
            -transform.position[2],
        ],
    );
    position
        .iter()
        .all(|value| value.is_finite())
        .then_some(Transform {
            position,
            orientation,
        })
}

fn to_xr_pose(transform: Transform) -> Option<xr::Posef> {
    let position = transform.position.map(|value| value as f32);
    let orientation = transform.orientation.map(|value| value as f32);
    if !position
        .iter()
        .chain(&orientation)
        .all(|value| value.is_finite())
    {
        return None;
    }
    Some(xr::Posef {
        orientation: xr::Quaternionf {
            x: orientation[0],
            y: orientation[1],
            z: orientation[2],
            w: orientation[3],
        },
        position: xr::Vector3f {
            x: position[0],
            y: position[1],
            z: position[2],
        },
    })
}

fn normalize_quaternion(quaternion: [f64; 4]) -> Option<[f64; 4]> {
    if !quaternion.iter().all(|value| value.is_finite()) {
        return None;
    }
    let norm_squared = dot(quaternion, quaternion);
    if !norm_squared.is_finite() || norm_squared <= MIN_QUATERNION_NORM_SQUARED {
        return None;
    }
    let inverse_norm = norm_squared.sqrt().recip();
    Some(quaternion.map(|value| value * inverse_norm))
}

fn multiply(left: [f64; 4], right: [f64; 4]) -> [f64; 4] {
    let [lx, ly, lz, lw] = left;
    let [rx, ry, rz, rw] = right;
    [
        lw * rx + lx * rw + ly * rz - lz * ry,
        lw * ry - lx * rz + ly * rw + lz * rx,
        lw * rz + lx * ry - ly * rx + lz * rw,
        lw * rw - lx * rx - ly * ry - lz * rz,
    ]
}

fn conjugate(quaternion: [f64; 4]) -> [f64; 4] {
    [
        -quaternion[0],
        -quaternion[1],
        -quaternion[2],
        quaternion[3],
    ]
}

fn rotate(quaternion: [f64; 4], vector: [f64; 3]) -> [f64; 3] {
    let q_vector = [quaternion[0], quaternion[1], quaternion[2]];
    let first_cross = cross(q_vector, vector);
    let twice_cross = first_cross.map(|value| value * 2.0);
    let second_cross = cross(q_vector, twice_cross);
    [
        vector[0] + quaternion[3] * twice_cross[0] + second_cross[0],
        vector[1] + quaternion[3] * twice_cross[1] + second_cross[1],
        vector[2] + quaternion[3] * twice_cross[2] + second_cross[2],
    ]
}

fn cross(left: [f64; 3], right: [f64; 3]) -> [f64; 3] {
    [
        left[1] * right[2] - left[2] * right[1],
        left[2] * right[0] - left[0] * right[2],
        left[0] * right[1] - left[1] * right[0],
    ]
}

fn dot(left: [f64; 4], right: [f64; 4]) -> f64 {
    left[0] * right[0] + left[1] * right[1] + left[2] * right[2] + left[3] * right[3]
}

#[cfg(test)]
mod tests {
    use openxr_sys as xr;
    use snail_core::{Pose, PoseComponentState, PoseSample, PoseValidity};

    use super::transform_stereo_eyes;

    fn pose(position: [f32; 3], orientation: [f32; 4]) -> xr::Posef {
        xr::Posef {
            orientation: xr::Quaternionf {
                x: orientation[0],
                y: orientation[1],
                z: orientation[2],
                w: orientation[3],
            },
            position: xr::Vector3f {
                x: position[0],
                y: position[1],
                z: position[2],
            },
        }
    }

    fn remote(position: [f32; 3], orientation: [f32; 4]) -> PoseSample {
        PoseSample {
            pose: Pose {
                position,
                orientation,
                ..Pose::IDENTITY
            },
            validity: PoseValidity {
                position: PoseComponentState::Tracked,
                orientation: PoseComponentState::Tracked,
                linear_velocity_valid: false,
                angular_velocity_valid: false,
            },
            predicted: false,
        }
    }

    fn eye_position(eye: xr::Posef) -> [f32; 3] {
        [eye.position.x, eye.position.y, eye.position.z]
    }

    #[test]
    fn identity_remote_pose_preserves_both_runtime_eyes() {
        let eyes = [
            pose([-0.032, 0.0, 0.0], [0.0, 0.0, 0.0, 1.0]),
            pose([0.032, 0.0, 0.0], [0.0, 0.0, 0.0, 1.0]),
        ];
        assert_eq!(
            transform_stereo_eyes(eyes, remote([0.0; 3], [0.0, 0.0, 0.0, 1.0])),
            Some(eyes)
        );
    }

    #[test]
    fn translated_head_moves_both_eyes_and_preserves_stereo_separation() {
        let eyes = [
            pose([-0.032, 0.0, 0.0], [0.0, 0.0, 0.0, 1.0]),
            pose([0.032, 0.0, 0.0], [0.0, 0.0, 0.0, 1.0]),
        ];
        let transformed =
            transform_stereo_eyes(eyes, remote([1.0, 2.0, -0.5], [0.0, 0.0, 0.0, 1.0]))
                .expect("well-formed stereo and head poses transform");

        let left = eye_position(transformed[0]);
        let right = eye_position(transformed[1]);
        assert!((left[0] - 0.968).abs() < 1.0e-6);
        assert!((left[1] - 2.0).abs() < 1.0e-6);
        assert!((left[2] + 0.5).abs() < 1.0e-6);
        assert!((right[0] - 1.032).abs() < 1.0e-6);
        assert!((right[1] - 2.0).abs() < 1.0e-6);
        assert!((right[2] + 0.5).abs() < 1.0e-6);
        assert!((right[0] - left[0] - 0.064).abs() < 1.0e-6);
    }

    #[test]
    fn rotation_preserves_eye_offset_under_the_same_rigid_delta() {
        let eyes = [
            pose([-0.032, 0.0, 0.0], [0.0, 0.0, 0.0, 1.0]),
            pose([0.032, 0.0, 0.0], [0.0, 0.0, 0.0, 1.0]),
        ];
        let half_sqrt = 0.5_f32.sqrt();
        let transformed =
            transform_stereo_eyes(eyes, remote([0.0; 3], [0.0, half_sqrt, 0.0, half_sqrt]))
                .expect("well-formed rotation transforms");

        assert!((eye_position(transformed[0])[2] - 0.032).abs() < 1.0e-6);
        assert!((eye_position(transformed[1])[2] + 0.032).abs() < 1.0e-6);
    }

    #[test]
    fn translated_app_space_and_antipodal_quaternions_keep_a_valid_stereo_center() {
        let eyes = [
            pose([1.0 - 0.032, 2.0, -0.5], [0.0, 0.0, 0.0, 1.0]),
            pose([1.0 + 0.032, 2.0, -0.5], [0.0, 0.0, 0.0, -1.0]),
        ];
        let transformed =
            transform_stereo_eyes(eyes, remote([0.0; 3], [0.0, 0.0, 0.0, 1.0])).unwrap();
        assert!((transformed[0].position.x + 0.032).abs() < 1e-6);
        assert!((transformed[1].position.x - 0.032).abs() < 1e-6);
        for eye in transformed {
            assert!(eye.position.y.abs() < 1e-6 && eye.position.z.abs() < 1e-6);
            assert!((eye.orientation.w.abs() - 1.0).abs() < 1e-6);
        }
    }

    #[test]
    fn invalid_pose_or_degenerate_eye_pair_fails_closed() {
        let eyes = [
            pose([-0.032, 0.0, 0.0], [0.0, 0.0, 0.0, 1.0]),
            pose([0.032, 0.0, 0.0], [0.0, 0.0, 0.0, 1.0]),
        ];
        let mut invalid = remote([0.0; 3], [0.0, 0.0, 0.0, 1.0]);
        invalid.validity.position = PoseComponentState::Invalid;
        assert_eq!(transform_stereo_eyes(eyes, invalid), None);

        let degenerate = [eyes[0], pose([0.032, 0.0, 0.0], [0.0; 4])];
        assert_eq!(
            transform_stereo_eyes(degenerate, remote([0.0; 3], [0.0, 0.0, 0.0, 1.0])),
            None
        );
    }
}
