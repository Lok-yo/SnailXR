//! Pure tracking normalization helpers shared with the Android adapter.

use snail_core::{ControllerPoseSample, PoseComponentState, PoseSample, ReferenceSpaceGeneration};

const ORIENTATION_TOLERANCE: f32 = 0.01;
const POSITION_CHANGE_METRES: f32 = 0.001;
const ORIENTATION_DOT_CHANGE: f32 = 0.000_01;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ObservationState {
    Inactive,
    Invalid,
    Inferred,
    Tracked,
}

pub(crate) const fn component_state(valid: bool, tracked: bool) -> PoseComponentState {
    if !valid {
        PoseComponentState::Invalid
    } else if tracked {
        PoseComponentState::Tracked
    } else {
        PoseComponentState::Valid
    }
}

pub(crate) const fn observation_state(sample: Option<&PoseSample>) -> ObservationState {
    let Some(sample) = sample else {
        return ObservationState::Inactive;
    };
    if !sample.validity.position.is_valid() || !sample.validity.orientation.is_valid() {
        ObservationState::Invalid
    } else if sample.validity.position.is_tracked() && sample.validity.orientation.is_tracked() {
        ObservationState::Tracked
    } else {
        ObservationState::Inferred
    }
}

/// Replaces runtime-undefined values for invalid components with deterministic
/// neutral values before they cross the OpenXR adapter boundary.
pub(crate) fn canonicalize_invalid_components(mut sample: PoseSample) -> PoseSample {
    if !sample.validity.position.is_valid() {
        sample.pose.position = [0.0; 3];
    }
    if !sample.validity.orientation.is_valid() {
        sample.pose.orientation = [0.0, 0.0, 0.0, 1.0];
    }
    if !sample.validity.linear_velocity_valid {
        sample.pose.linear_velocity = [0.0; 3];
    }
    if !sample.validity.angular_velocity_valid {
        sample.pose.angular_velocity = [0.0; 3];
    }
    sample
}

pub(crate) const fn reference_change_is_effective(
    change_time_ns: i64,
    evaluation_time_ns: i64,
) -> bool {
    evaluation_time_ns >= change_time_ns
}

pub(crate) fn pose_sample_is_well_formed(sample: PoseSample) -> bool {
    sample.pose.is_finite()
        && (!sample.validity.orientation.is_valid()
            || sample
                .pose
                .has_normalized_orientation(ORIENTATION_TOLERANCE))
}

pub(crate) fn pose_changed(previous: PoseSample, current: PoseSample) -> bool {
    let position_changed = previous.validity.position.is_valid()
        && current.validity.position.is_valid()
        && previous
            .pose
            .position
            .iter()
            .zip(current.pose.position)
            .any(|(left, right)| (*left - right).abs() >= POSITION_CHANGE_METRES);

    let orientation_changed =
        previous.validity.orientation.is_valid() && current.validity.orientation.is_valid() && {
            let dot = previous
                .pose
                .orientation
                .iter()
                .zip(current.pose.orientation)
                .map(|(left, right)| *left * right)
                .sum::<f32>()
                .abs();
            (1.0 - dot).abs() >= ORIENTATION_DOT_CHANGE
        };

    position_changed || orientation_changed
}

/// Last located controller grip poses, replayed frozen while the session is
/// `VISIBLE` but not `FOCUSED` (the Meta Horizon system menu is open).
///
/// Actions are inactive without focus, but the PC must keep receiving head
/// tracking or it rejects every video frame as late and the stream freezes.
/// Holding the controllers where they were keeps the game's hands in place
/// instead of disconnecting them; input is neutral because no snapshot is read.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct ControllerPoseHold {
    generation: Option<ReferenceSpaceGeneration>,
    last: [Option<ControllerPoseSample>; 2],
}

impl ControllerPoseHold {
    /// Records the controllers located on a focused frame (`None` = inactive).
    ///
    /// A new reference-space generation clears any prior poses because their
    /// coordinates belong to the previous origin. Within the same generation,
    /// an inactive hand clears its slot while a transient invalid sample keeps
    /// the last valid pose for unfocused replay.
    pub(crate) fn observe(
        &mut self,
        generation: ReferenceSpaceGeneration,
        located: [Option<ControllerPoseSample>; 2],
    ) {
        if self.generation != Some(generation) {
            self.generation = Some(generation);
            self.last = [None; 2];
        }
        for (slot, sample) in self.last.iter_mut().zip(located) {
            match sample {
                None => *slot = None,
                Some(controller)
                    if controller.pose.validity.position.is_valid()
                        && controller.pose.validity.orientation.is_valid() =>
                {
                    *slot = Some(controller);
                }
                Some(_) => {}
            }
        }
    }

    /// Last focused poses in `generation` with zero velocity, so nothing
    /// extrapolates them. Returns `[None, None]` if the reference space has
    /// changed since those poses were recorded.
    pub(crate) fn held(
        &self,
        generation: ReferenceSpaceGeneration,
    ) -> [Option<ControllerPoseSample>; 2] {
        if self.generation != Some(generation) {
            return [None; 2];
        }
        self.last.map(|controller| {
            controller.map(|mut controller| {
                controller.pose = freeze_pose_sample(controller.pose);
                controller
            })
        })
    }

    pub(crate) fn clear(&mut self) {
        self.generation = None;
        self.last = [None; 2];
    }
}

/// A stationary, non-predicted copy of `sample`.
pub(crate) fn freeze_pose_sample(mut sample: PoseSample) -> PoseSample {
    sample.pose.linear_velocity = [0.0; 3];
    sample.pose.angular_velocity = [0.0; 3];
    sample.validity.linear_velocity_valid = false;
    sample.validity.angular_velocity_valid = false;
    sample.predicted = false;
    sample
}

#[cfg(test)]
mod tests {
    use snail_core::{
        ControllerId, ControllerPoseSample, Pose, PoseComponentState, PoseSample, PoseValidity,
        ReferenceSpaceGeneration,
    };

    use super::{
        canonicalize_invalid_components, component_state, observation_state, pose_changed,
        pose_sample_is_well_formed, reference_change_is_effective, ControllerPoseHold,
        ObservationState,
    };

    fn sample(position: PoseComponentState, orientation: PoseComponentState) -> PoseSample {
        PoseSample {
            pose: Pose::IDENTITY,
            validity: PoseValidity {
                position,
                orientation,
                linear_velocity_valid: false,
                angular_velocity_valid: false,
            },
            predicted: true,
        }
    }

    #[test]
    fn invalid_precedes_a_contradictory_native_tracked_bit() {
        assert_eq!(component_state(false, true), PoseComponentState::Invalid);
        assert_eq!(component_state(true, false), PoseComponentState::Valid);
        assert_eq!(component_state(true, true), PoseComponentState::Tracked);
    }

    #[test]
    fn observation_classification_requires_both_pose_components() {
        assert_eq!(observation_state(None), ObservationState::Inactive);
        assert_eq!(
            observation_state(Some(&sample(
                PoseComponentState::Tracked,
                PoseComponentState::Invalid,
            ))),
            ObservationState::Invalid
        );
        assert_eq!(
            observation_state(Some(&sample(
                PoseComponentState::Tracked,
                PoseComponentState::Valid,
            ))),
            ObservationState::Inferred
        );
        assert_eq!(
            observation_state(Some(&sample(
                PoseComponentState::Tracked,
                PoseComponentState::Tracked,
            ))),
            ObservationState::Tracked
        );
    }

    #[test]
    fn valid_orientation_is_finite_and_normalized() {
        let valid = sample(PoseComponentState::Tracked, PoseComponentState::Tracked);
        assert!(pose_sample_is_well_formed(valid));

        let mut invalid = valid;
        invalid.pose.orientation = [0.0; 4];
        assert!(!pose_sample_is_well_formed(invalid));

        invalid.validity.orientation = PoseComponentState::Invalid;
        assert!(pose_sample_is_well_formed(invalid));

        invalid.pose.position[0] = f32::NAN;
        assert!(!pose_sample_is_well_formed(invalid));
    }

    #[test]
    fn invalid_runtime_components_are_canonicalized_before_validation() {
        let mut invalid = sample(PoseComponentState::Invalid, PoseComponentState::Invalid);
        invalid.pose.position = [f32::NAN, f32::INFINITY, f32::NEG_INFINITY];
        invalid.pose.orientation = [f32::NAN; 4];
        invalid.pose.linear_velocity = [f32::NAN; 3];
        invalid.pose.angular_velocity = [f32::NAN; 3];

        let canonical = canonicalize_invalid_components(invalid);
        assert_eq!(canonical.pose.position, [0.0; 3]);
        assert_eq!(canonical.pose.orientation, [0.0, 0.0, 0.0, 1.0]);
        assert_eq!(canonical.pose.linear_velocity, [0.0; 3]);
        assert_eq!(canonical.pose.angular_velocity, [0.0; 3]);
        assert!(pose_sample_is_well_formed(canonical));

        let mut valid = sample(PoseComponentState::Tracked, PoseComponentState::Tracked);
        valid.pose.position[0] = f32::NAN;
        assert!(!pose_sample_is_well_formed(
            canonicalize_invalid_components(valid)
        ));
    }

    #[test]
    fn reference_change_becomes_effective_at_its_declared_time() {
        assert!(!reference_change_is_effective(10_000, 9_999));
        assert!(reference_change_is_effective(10_000, 10_000));
        assert!(reference_change_is_effective(10_000, 10_001));
    }

    #[test]
    fn movement_observation_uses_bounded_position_and_quaternion_thresholds() {
        let original = sample(PoseComponentState::Tracked, PoseComponentState::Tracked);
        let mut moved = original;
        moved.pose.position[0] = 0.002;
        assert!(pose_changed(original, moved));

        let mut rotated = original;
        rotated.pose.orientation = [0.0, 0.0, 0.01, 0.999_95];
        assert!(pose_sample_is_well_formed(rotated));
        assert!(pose_changed(original, rotated));

        let mut invalid_move = moved;
        invalid_move.validity.position = PoseComponentState::Invalid;
        assert!(!pose_changed(original, invalid_move));
    }

    #[test]
    fn controller_hold_replays_last_focused_pose_without_motion() {
        let gen1 = ReferenceSpaceGeneration::INITIAL;
        let gen2 = gen1.checked_next().expect("next generation");
        let mut moving = sample(PoseComponentState::Tracked, PoseComponentState::Tracked);
        moving.pose.position = [0.1, 1.2, -0.3];
        moving.pose.linear_velocity = [1.0, 0.0, 0.0];
        moving.pose.angular_velocity = [0.0, 2.0, 0.0];
        moving.validity.linear_velocity_valid = true;
        moving.validity.angular_velocity_valid = true;
        let left = ControllerPoseSample {
            controller_id: ControllerId::LEFT,
            pose: moving,
        };

        let mut hold = ControllerPoseHold::default();
        assert_eq!(hold.held(gen1), [None, None]);
        hold.observe(gen1, [Some(left), None]);

        let [held_left, held_right] = hold.held(gen1);
        let held_left = held_left.expect("left controller is held");
        assert_eq!(held_left.controller_id, ControllerId::LEFT);
        assert_eq!(held_left.pose.pose.position, [0.1, 1.2, -0.3]);
        assert_eq!(
            held_left.pose.validity.position,
            PoseComponentState::Tracked
        );
        assert_eq!(held_left.pose.pose.linear_velocity, [0.0; 3]);
        assert_eq!(held_left.pose.pose.angular_velocity, [0.0; 3]);
        assert!(!held_left.pose.validity.linear_velocity_valid);
        assert!(!held_left.pose.validity.angular_velocity_valid);
        assert!(!held_left.pose.predicted);
        assert_eq!(held_right, None, "an inactive controller stays absent");

        // A transient invalid sample preserves the last valid pose in the same generation.
        let invalid_left = ControllerPoseSample {
            controller_id: ControllerId::LEFT,
            pose: sample(PoseComponentState::Invalid, PoseComponentState::Tracked),
        };
        hold.observe(gen1, [Some(invalid_left), None]);
        assert_eq!(
            hold.held(gen1)[0]
                .expect("valid pose preserved")
                .pose
                .pose
                .position,
            [0.1, 1.2, -0.3]
        );

        // A reference-space recenter invalidates poses from the previous origin.
        assert_eq!(hold.held(gen2), [None, None]);
        hold.observe(gen2, [Some(invalid_left), None]);
        assert_eq!(hold.held(gen2), [None, None]);

        let mut recentered_right = sample(PoseComponentState::Tracked, PoseComponentState::Tracked);
        recentered_right.pose.position = [-0.2, 1.1, -0.4];
        let right = ControllerPoseSample {
            controller_id: ControllerId::RIGHT,
            pose: recentered_right,
        };
        hold.observe(gen2, [None, Some(right)]);
        assert_eq!(hold.held(gen2)[0], None);
        assert_eq!(
            hold.held(gen2)[1]
                .expect("right controller held in gen2")
                .pose
                .pose
                .position,
            [-0.2, 1.1, -0.4]
        );

        hold.clear();
        assert_eq!(hold.held(gen2), [None, None]);
    }
}
