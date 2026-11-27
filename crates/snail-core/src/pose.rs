//! Runtime-neutral pose values.

/// Position, orientation, and velocities in SnailXR coordinates.
///
/// SnailXR coordinates are right-handed: +X points right, +Y points up, and
/// -Z points forward. Position is measured in metres. Orientation is a
/// quaternion ordered `[x, y, z, w]`. Linear velocity is measured in metres
/// per second and angular velocity in radians per second.
///
/// This value deliberately contains no native runtime handle or timestamp.
/// Protocol and runtime boundaries must preserve pose validity/evaluation time
/// alongside the pose when those milestones are implemented.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Pose {
    /// Position `[x, y, z]` in metres.
    pub position: [f32; 3],
    /// Unit quaternion `[x, y, z, w]`.
    pub orientation: [f32; 4],
    /// Linear velocity `[x, y, z]` in metres per second.
    pub linear_velocity: [f32; 3],
    /// Angular velocity `[x, y, z]` in radians per second.
    pub angular_velocity: [f32; 3],
}

impl Pose {
    /// Identity pose at the origin with zero velocity.
    pub const IDENTITY: Self = Self {
        position: [0.0; 3],
        orientation: [0.0, 0.0, 0.0, 1.0],
        linear_velocity: [0.0; 3],
        angular_velocity: [0.0; 3],
    };

    /// Returns whether every component is finite.
    pub fn is_finite(&self) -> bool {
        self.position
            .iter()
            .chain(&self.orientation)
            .chain(&self.linear_velocity)
            .chain(&self.angular_velocity)
            .all(|component| component.is_finite())
    }

    /// Returns whether the quaternion's squared length is within `tolerance` of one.
    ///
    /// A negative or non-finite tolerance is invalid and returns `false`.
    pub fn has_normalized_orientation(&self, tolerance: f32) -> bool {
        if !tolerance.is_finite() || tolerance < 0.0 {
            return false;
        }

        let length_squared = self
            .orientation
            .iter()
            .map(|component| component * component)
            .sum::<f32>();

        length_squared.is_finite() && (length_squared - 1.0).abs() <= tolerance
    }
}

impl Default for Pose {
    fn default() -> Self {
        Self::IDENTITY
    }
}

#[cfg(test)]
mod tests {
    use super::Pose;

    #[test]
    fn identity_pose_is_finite_and_normalized() {
        assert!(Pose::IDENTITY.is_finite());
        assert!(Pose::IDENTITY.has_normalized_orientation(f32::EPSILON));
    }

    #[test]
    fn invalid_pose_components_are_observable() {
        let mut pose = Pose::IDENTITY;
        pose.position[0] = f32::NAN;
        assert!(!pose.is_finite());

        let mut pose = Pose::IDENTITY;
        pose.orientation = [0.0; 4];
        assert!(!pose.has_normalized_orientation(0.001));
        assert!(!pose.has_normalized_orientation(f32::NAN));
    }
}
