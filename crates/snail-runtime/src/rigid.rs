//! Checked rigid transforms; no scale, SDK coordinates, or native handles.

use snail_core::{Pose, PoseSample};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TransformError {
    NonFinite,
    InvalidOrientation,
    OutOfRange,
}

/// `destination_from_source`, in metres and `[x, y, z, w]` orientation.
/// Construction validates and normalizes near-unit quaternions only.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RigidTransform {
    translation: [f64; 3],
    rotation: [f64; 4],
}

impl RigidTransform {
    pub const IDENTITY: Self = Self {
        translation: [0.0; 3],
        rotation: [0.0, 0.0, 0.0, 1.0],
    };

    pub fn new(translation: [f32; 3], rotation: [f32; 4]) -> Result<Self, TransformError> {
        if !translation.iter().all(|value| value.is_finite()) {
            return Err(TransformError::NonFinite);
        }
        Ok(Self {
            translation: translation.map(f64::from),
            rotation: unit(rotation.map(f64::from))?,
        })
    }

    /// Velocities are not part of a coordinate-frame transform.
    pub fn from_pose(pose: Pose) -> Result<Self, TransformError> {
        Self::new(pose.position, pose.orientation)
    }

    pub fn to_pose(self) -> Result<Pose, TransformError> {
        Ok(Pose {
            position: narrow(self.translation)?,
            orientation: narrow(self.rotation)?,
            ..Pose::IDENTITY
        })
    }

    /// `a_from_b.compose(b_from_c)` gives `a_from_c`.
    pub fn compose(self, other: Self) -> Result<Self, TransformError> {
        let rotated = rotate(self.rotation, other.translation);
        let result = Self {
            translation: std::array::from_fn(|axis| self.translation[axis] + rotated[axis]),
            rotation: unit(multiply(self.rotation, other.rotation))?,
        };
        // Do not keep a transform which cannot cross the portable f32 boundary.
        result.to_pose()?;
        Ok(result)
    }

    pub fn inverse(self) -> Result<Self, TransformError> {
        let rotation = conjugate(self.rotation);
        let result = Self {
            translation: rotate(rotation, self.translation.map(|value| -value)),
            rotation,
        };
        result.to_pose()?;
        Ok(result)
    }

    /// Invalid components remain invalid and become harmless placeholders.
    /// Valid velocities rotate without translation; validity/prediction is unchanged.
    pub fn apply_sample(self, source: PoseSample) -> Result<PoseSample, TransformError> {
        let mut pose = Pose::IDENTITY;
        if source.validity.position.is_valid() {
            let vector = finite(source.pose.position)?;
            let rotated = rotate(self.rotation, vector);
            pose.position = narrow(std::array::from_fn(|axis| {
                rotated[axis] + self.translation[axis]
            }))?;
        }
        if source.validity.orientation.is_valid() {
            pose.orientation = narrow(unit(multiply(
                self.rotation,
                unit(source.pose.orientation.map(f64::from))?,
            ))?)?;
        }
        if source.validity.linear_velocity_valid {
            pose.linear_velocity =
                narrow(rotate(self.rotation, finite(source.pose.linear_velocity)?))?;
        }
        if source.validity.angular_velocity_valid {
            pose.angular_velocity =
                narrow(rotate(self.rotation, finite(source.pose.angular_velocity)?))?;
        }
        Ok(PoseSample { pose, ..source })
    }
}

fn finite(values: [f32; 3]) -> Result<[f64; 3], TransformError> {
    if values.iter().all(|value| value.is_finite()) {
        Ok(values.map(f64::from))
    } else {
        Err(TransformError::NonFinite)
    }
}

fn narrow<const N: usize>(values: [f64; N]) -> Result<[f32; N], TransformError> {
    if values.iter().any(|value| !value.is_finite()) {
        return Err(TransformError::NonFinite);
    }
    let output = values.map(|value| value as f32);
    if output.iter().any(|value| !value.is_finite()) {
        return Err(TransformError::OutOfRange);
    }
    Ok(output)
}

fn unit(q: [f64; 4]) -> Result<[f64; 4], TransformError> {
    if q.iter().any(|value| !value.is_finite()) {
        return Err(TransformError::NonFinite);
    }
    let norm = q.iter().map(|value| value * value).sum::<f64>();
    if (norm - 1.0).abs() > 0.02 {
        return Err(TransformError::InvalidOrientation);
    }
    Ok(q.map(|value| value / norm.sqrt()))
}

fn conjugate(q: [f64; 4]) -> [f64; 4] {
    [-q[0], -q[1], -q[2], q[3]]
}

fn multiply(a: [f64; 4], b: [f64; 4]) -> [f64; 4] {
    [
        a[3] * b[0] + a[0] * b[3] + a[1] * b[2] - a[2] * b[1],
        a[3] * b[1] - a[0] * b[2] + a[1] * b[3] + a[2] * b[0],
        a[3] * b[2] + a[0] * b[1] - a[1] * b[0] + a[2] * b[3],
        a[3] * b[3] - a[0] * b[0] - a[1] * b[1] - a[2] * b[2],
    ]
}

fn rotate(q: [f64; 4], v: [f64; 3]) -> [f64; 3] {
    let result = multiply(multiply(q, [v[0], v[1], v[2], 0.0]), conjugate(q));
    [result[0], result[1], result[2]]
}

#[cfg(test)]
mod tests {
    use super::*;
    use snail_core::{PoseComponentState, PoseValidity};

    fn sample() -> PoseSample {
        PoseSample {
            pose: Pose {
                position: [1.0, 2.0, 3.0],
                linear_velocity: [1.0, 0.0, 0.0],
                angular_velocity: [0.0, 0.0, 2.0],
                ..Pose::IDENTITY
            },
            validity: PoseValidity {
                position: PoseComponentState::Tracked,
                orientation: PoseComponentState::Valid,
                linear_velocity_valid: true,
                angular_velocity_valid: true,
            },
            predicted: true,
        }
    }

    #[test]
    fn rotation_translation_and_velocities_use_the_same_rigid_frame() {
        let s = std::f32::consts::FRAC_1_SQRT_2;
        let transform = RigidTransform::new([10.0, 0.0, -2.0], [0.0, s, 0.0, s]).unwrap();
        let output = transform.apply_sample(sample()).unwrap();
        for (actual, expected) in output.pose.position.into_iter().zip([13.0, 2.0, -3.0]) {
            assert!((actual - expected).abs() < 0.00001);
        }
        assert!((output.pose.linear_velocity[2] + 1.0).abs() < 0.00001);
        assert!((output.pose.angular_velocity[0] - 2.0).abs() < 0.00001);
        assert_eq!(output.validity, sample().validity);
        assert_eq!(output.predicted, sample().predicted);
        let roundtrip = transform.inverse().unwrap().apply_sample(output).unwrap();
        for (actual, expected) in roundtrip
            .pose
            .position
            .into_iter()
            .zip(sample().pose.position)
        {
            assert!((actual - expected).abs() < 0.00001);
        }
    }

    #[test]
    fn quaternion_sign_does_not_change_the_frame() {
        let a = RigidTransform::new([1.0, 2.0, 3.0], [0.0, 0.0, 1.0, 0.0]).unwrap();
        let b = RigidTransform::new([1.0, 2.0, 3.0], [0.0, 0.0, -1.0, 0.0]).unwrap();
        assert_eq!(
            a.apply_sample(sample()).unwrap().pose.position,
            b.apply_sample(sample()).unwrap().pose.position
        );
    }

    #[test]
    fn invalid_components_are_not_transformed_or_promoted() {
        let input = PoseSample {
            pose: Pose {
                position: [f32::NAN; 3],
                orientation: [0.0; 4],
                linear_velocity: [f32::NAN; 3],
                ..Pose::IDENTITY
            },
            validity: PoseValidity::INVALID,
            predicted: false,
        };
        let output = RigidTransform::IDENTITY.apply_sample(input).unwrap();
        assert_eq!(output.pose, Pose::IDENTITY);
        assert_eq!(output.validity, PoseValidity::INVALID);
    }

    #[test]
    fn invalid_quaternions_nan_and_f32_overflow_are_rejected() {
        assert_eq!(
            RigidTransform::new([0.0; 3], [0.0; 4]),
            Err(TransformError::InvalidOrientation)
        );
        assert_eq!(
            RigidTransform::new([f32::NAN; 3], [0.0, 0.0, 0.0, 1.0]),
            Err(TransformError::NonFinite)
        );
        let huge = RigidTransform::new([f32::MAX; 3], Pose::IDENTITY.orientation).unwrap();
        assert_eq!(huge.compose(huge), Err(TransformError::OutOfRange));
    }
}
