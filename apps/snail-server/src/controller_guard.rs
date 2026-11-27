//! Controller tracking-loss safeguards (MB-4), off by default.
//!
//! When Meta loses sight of a controller it either keeps extrapolating from the
//! IMU (position `Valid` without `Tracked`, with a velocity VRChat integrates, so
//! the hand "flies away") or reports the position invalid (canonicalised to the
//! origin, so the hand jumps or jitters). [`ControllerGuard`] sits between the
//! decoded tracking and the Canal A v2 slot and, per controller:
//!
//! 1. detects loss: position not `Tracked`, a non-finite sample, or an implied
//!    speed above [`MAX_LINEAR_SPEED_M_S`] from the last good sample;
//! 2. holds the controller where it was relative to the head (yaw frame), so the
//!    hand follows the body; orientation stays live while it is valid, velocities
//!    are forced to zero and the hand never strays beyond [`MAX_REACH_M`];
//! 3. on recovery, eases from the held pose to the real one in [`EASE_IN_S`]
//!    (lerp + slerp) unless both are closer than [`RESUME_MAX_MOVE_M`] and
//!    [`RESUME_MAX_TURN_RAD`];
//! 4. after [`LONG_HOLD_S`] marks the held sample with
//!    [`PoseSample::mark_long_hold`], which `snail-vrclient` reports as
//!    `Fallback_RotationOnly`.
//!
//! Held output is position `Valid` (never `Tracked`) with both velocities
//! invalid. Disabled, [`ControllerGuard::filter`] returns its input unchanged.
//!
//! The module is pure: time is injected as a monotonic [`Duration`] and the only
//! dependency is `snail-core`.

use std::time::Duration;

use snail_core::{Pose, PoseComponentState, PoseSample, PoseValidity};

/// Implied speed from the last good sample above which a sample is rejected.
pub const MAX_LINEAR_SPEED_M_S: f32 = 6.0;
/// Resume without easing when the held and real poses differ by less than this.
pub const RESUME_MAX_MOVE_M: f32 = 0.20;
/// Resume without easing when the held and real orientations differ by less than this.
pub const RESUME_MAX_TURN_RAD: f32 = 0.5;
/// The last good sample is stale after this gap; the speed gate no longer applies.
pub const MAX_GAP_S: f32 = 0.25;
/// A held controller stays within this distance of the head.
pub const MAX_REACH_M: f32 = 1.0;
/// Length of the ease from the held pose to the real one.
pub const EASE_IN_S: f32 = 0.150;
/// Hold duration after which the sample is marked as a long hold.
pub const LONG_HOLD_S: f32 = 2.0;
/// Floor for the interval used to derive a speed, so duplicate or near-simultaneous
/// samples do not read as huge velocities.
const MIN_SPEED_DT_S: f32 = 0.008;

type Vec3 = [f32; 3];
type Quat = [f32; 4];

const QUAT_IDENTITY: Quat = [0.0, 0.0, 0.0, 1.0];

/// Per-controller loss guard. Index 0 is the left controller, 1 the right one.
#[derive(Clone, Debug, Default)]
pub struct ControllerGuard {
    enabled: bool,
    head: Option<HeadFrame>,
    last_yaw: f32,
    sides: [Side; 2],
}

#[derive(Clone, Copy, Debug)]
struct HeadFrame {
    position: Vec3,
    /// Rotation about +Y only (the head's yaw).
    yaw: Quat,
}

#[derive(Clone, Copy, Debug, Default)]
struct Side {
    mode: Mode,
    good: Option<Good>,
    /// Last guarded output, relative to the head frame (anchor for a loss while easing).
    last_out: Option<Rel>,
}

/// Position and orientation relative to the head's yaw frame.
#[derive(Clone, Copy, Debug)]
struct Rel {
    position: Vec3,
    rotation: Quat,
}

#[derive(Clone, Copy, Debug)]
struct Good {
    at: Duration,
    position: Vec3,
    rel: Rel,
}

#[derive(Clone, Copy, Debug, Default)]
enum Mode {
    #[default]
    Tracking,
    Held {
        since: Duration,
        rel: Rel,
    },
    Easing {
        start: Duration,
        from: Rel,
    },
}

impl ControllerGuard {
    /// A disabled guard.
    pub fn new() -> Self {
        Self::default()
    }

    /// Turns the guard on or off. Any change drops all history, so a guard that
    /// has been off never resumes from stale state.
    pub fn set_enabled(&mut self, enabled: bool) {
        if self.enabled != enabled {
            self.reset();
            self.enabled = enabled;
        }
    }

    /// Forgets the head and every controller (new session, recenter, clear).
    pub fn reset(&mut self) {
        self.head = None;
        self.last_yaw = 0.0;
        self.sides = [Side::default(); 2];
    }

    /// Forgets one controller (disconnect or reconnect).
    pub fn reset_side(&mut self, side: usize) {
        if let Some(state) = self.sides.get_mut(side) {
            *state = Side::default();
        }
    }

    /// Records the live head. An invalid or malformed head leaves the last good
    /// one in use.
    pub fn update_head(&mut self, head: &PoseSample) {
        if !self.enabled || !usable_head(head) {
            return;
        }
        let orientation = normalize(head.pose.orientation).unwrap_or(QUAT_IDENTITY);
        let yaw = yaw_of(orientation).unwrap_or(self.last_yaw);
        self.last_yaw = yaw;
        self.head = Some(HeadFrame {
            position: head.pose.position,
            yaw: yaw_quat(yaw),
        });
    }

    /// Guards one controller sample. `now` is any monotonic clock.
    ///
    /// Disabled, this returns `sample` unchanged.
    pub fn filter(
        &mut self,
        side: usize,
        now: Duration,
        connected: bool,
        sample: PoseSample,
    ) -> PoseSample {
        if !self.enabled || side >= self.sides.len() {
            return sample;
        }
        if !connected {
            self.reset_side(side);
            return sample;
        }
        let Some(head) = self.head else {
            return sanitize(sample);
        };
        let state = &mut self.sides[side];
        let finite = sample.pose.is_finite();
        let orientation_live = finite
            && sample.validity.orientation.is_valid()
            && sample.pose.has_normalized_orientation(0.02);
        let good = finite
            && sample.validity.position.is_tracked()
            && speed_ok(state.good, now, sample.pose.position);

        if good {
            let mut rel = to_rel(&head, sample.pose.position, sample.pose.orientation);
            if !orientation_live {
                if let Some(prev) = state.good {
                    rel.rotation = prev.rel.rotation;
                }
            }
            // Only a bad sample anchors a hold, so updating this first is safe.
            state.good = Some(Good {
                at: now,
                position: sample.pose.position,
                rel,
            });
        }

        let out = match (state.mode, good) {
            (Mode::Tracking, true) => return sample,
            (Mode::Tracking, false) => match state.good {
                Some(last) => {
                    state.mode = Mode::Held {
                        since: now,
                        rel: last.rel,
                    };
                    held_output(&head, last.rel, now, now, &sample, orientation_live)
                }
                None => return sanitize(sample),
            },
            (Mode::Held { since, rel }, false) => {
                held_output(&head, rel, since, now, &sample, orientation_live)
            }
            (Mode::Held { since, rel }, true) => {
                let held = held_output(&head, rel, since, now, &sample, orientation_live);
                // Ease from what was last published, not from the live orientation
                // `held_output` borrows, or a frozen orientation would snap.
                let mut from = to_rel(&head, held.pose.position, held.pose.orientation);
                if let Some(last) = state.last_out {
                    from.rotation = last.rotation;
                }
                let from_orientation = from_rel(&head, from).1;
                let mut start_pose = held.pose;
                start_pose.orientation = from_orientation;
                if close_enough(&start_pose, &sample.pose, orientation_live) {
                    state.mode = Mode::Tracking;
                    return sample;
                }
                state.mode = Mode::Easing { start: now, from };
                eased_output(&head, from, 0.0, &sample, orientation_live)
            }
            (Mode::Easing { start, from }, true) => {
                let t = now.saturating_sub(start).as_secs_f32() / EASE_IN_S;
                if t >= 1.0 {
                    state.mode = Mode::Tracking;
                    return sample;
                }
                eased_output(&head, from, t, &sample, orientation_live)
            }
            (Mode::Easing { .. }, false) => {
                let rel = state.last_out.or(state.good.map(|g| g.rel));
                match rel {
                    Some(rel) => {
                        state.mode = Mode::Held { since: now, rel };
                        held_output(&head, rel, now, now, &sample, orientation_live)
                    }
                    None => {
                        state.mode = Mode::Tracking;
                        return sanitize(sample);
                    }
                }
            }
        };
        state.last_out = Some(to_rel(&head, out.pose.position, out.pose.orientation));
        out
    }
}

/// A sample safe to publish when nothing can be held: non-finite data becomes the
/// canonical invalid pose, which `try_publish_controllers` would otherwise reject
/// for both controllers at once.
fn sanitize(sample: PoseSample) -> PoseSample {
    if sample.pose.is_finite() {
        sample
    } else {
        PoseSample {
            pose: Pose::IDENTITY,
            validity: PoseValidity::INVALID,
            predicted: false,
        }
    }
}

fn usable_head(head: &PoseSample) -> bool {
    head.validity.position.is_valid()
        && head.validity.orientation.is_valid()
        && head.pose.is_finite()
        && head.pose.has_normalized_orientation(0.02)
}

fn speed_ok(last: Option<Good>, now: Duration, position: Vec3) -> bool {
    let Some(last) = last else { return true };
    let dt = now.saturating_sub(last.at).as_secs_f32();
    if dt > MAX_GAP_S {
        return true;
    }
    distance(position, last.position) / dt.max(MIN_SPEED_DT_S) <= MAX_LINEAR_SPEED_M_S
}

fn close_enough(held: &Pose, real: &Pose, orientation_live: bool) -> bool {
    let turn = if orientation_live {
        angle_between(held.orientation, real.orientation)
    } else {
        0.0
    };
    distance(held.position, real.position) < RESUME_MAX_MOVE_M && turn < RESUME_MAX_TURN_RAD
}

/// Held pose re-projected with the live head. Orientation stays live when valid.
fn held_output(
    head: &HeadFrame,
    rel: Rel,
    since: Duration,
    now: Duration,
    live: &PoseSample,
    orientation_live: bool,
) -> PoseSample {
    let (position, rotation) = from_rel(head, rel);
    let position = clamp_reach(position, head.position);
    let (orientation, orientation_state) = if orientation_live {
        (live.pose.orientation, live.validity.orientation)
    } else {
        (rotation, PoseComponentState::Valid)
    };
    let mut out = PoseSample {
        pose: Pose {
            position,
            orientation,
            linear_velocity: [0.0; 3],
            angular_velocity: [0.0; 3],
        },
        validity: PoseValidity {
            position: PoseComponentState::Valid,
            orientation: orientation_state,
            linear_velocity_valid: false,
            angular_velocity_valid: false,
        },
        predicted: live.predicted && live.pose.is_finite(),
    };
    if now.saturating_sub(since).as_secs_f32() > LONG_HOLD_S {
        out.mark_long_hold();
    }
    out
}

/// Blend from the (body-locked) held pose towards the real one, `t` in `0..1`.
fn eased_output(
    head: &HeadFrame,
    from: Rel,
    t: f32,
    real: &PoseSample,
    orientation_live: bool,
) -> PoseSample {
    let (from_position, from_rotation) = from_rel(head, from);
    let position = lerp(from_position, real.pose.position, t);
    let orientation = if orientation_live {
        slerp(from_rotation, real.pose.orientation, t)
    } else {
        real.pose.orientation
    };
    PoseSample {
        pose: Pose {
            position,
            orientation,
            // The blend is not what the controller is doing; do not let the game extrapolate.
            linear_velocity: [0.0; 3],
            angular_velocity: [0.0; 3],
        },
        validity: PoseValidity {
            linear_velocity_valid: false,
            angular_velocity_valid: false,
            ..real.validity
        },
        predicted: real.predicted,
    }
}

fn to_rel(head: &HeadFrame, position: Vec3, orientation: Quat) -> Rel {
    let inverse = conjugate(head.yaw);
    Rel {
        position: rotate(inverse, sub(position, head.position)),
        rotation: normalize(mul(inverse, orientation)).unwrap_or(QUAT_IDENTITY),
    }
}

fn from_rel(head: &HeadFrame, rel: Rel) -> (Vec3, Quat) {
    let position = add(head.position, rotate(head.yaw, rel.position));
    let rotation = normalize(mul(head.yaw, rel.rotation)).unwrap_or(QUAT_IDENTITY);
    (position, rotation)
}

fn clamp_reach(position: Vec3, head: Vec3) -> Vec3 {
    let offset = sub(position, head);
    let length = norm(offset);
    if length > MAX_REACH_M {
        add(head, scale(offset, MAX_REACH_M / length))
    } else {
        position
    }
}

/// Yaw about +Y such that rotating `-Z` by it gives the head's horizontal
/// forward. Near vertical, the head's up vector (which points forward when looking
/// down and backward when looking up) takes over. `None` only when both are degenerate.
fn yaw_of(orientation: Quat) -> Option<f32> {
    let forward = rotate(orientation, [0.0, 0.0, -1.0]);
    let (x, z, flip) = if forward[0].hypot(forward[2]) > 0.35 {
        (forward[0], forward[2], 1.0)
    } else {
        let up = rotate(orientation, [0.0, 1.0, 0.0]);
        let flip = if forward[1] < 0.0 { 1.0 } else { -1.0 };
        (up[0], up[2], flip)
    };
    let (x, z) = (x * flip, z * flip);
    (x.hypot(z) > 1e-4).then(|| (-x).atan2(-z))
}

fn yaw_quat(yaw: f32) -> Quat {
    let half = yaw * 0.5;
    [0.0, half.sin(), 0.0, half.cos()]
}

fn add(a: Vec3, b: Vec3) -> Vec3 {
    [a[0] + b[0], a[1] + b[1], a[2] + b[2]]
}

fn sub(a: Vec3, b: Vec3) -> Vec3 {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

fn scale(a: Vec3, s: f32) -> Vec3 {
    [a[0] * s, a[1] * s, a[2] * s]
}

fn norm(a: Vec3) -> f32 {
    (a[0] * a[0] + a[1] * a[1] + a[2] * a[2]).sqrt()
}

fn distance(a: Vec3, b: Vec3) -> f32 {
    norm(sub(a, b))
}

fn lerp(a: Vec3, b: Vec3, t: f32) -> Vec3 {
    add(scale(a, 1.0 - t), scale(b, t))
}

fn conjugate(q: Quat) -> Quat {
    [-q[0], -q[1], -q[2], q[3]]
}

fn mul(a: Quat, b: Quat) -> Quat {
    let [ax, ay, az, aw] = a;
    let [bx, by, bz, bw] = b;
    [
        aw * bx + ax * bw + ay * bz - az * by,
        aw * by - ax * bz + ay * bw + az * bx,
        aw * bz + ax * by - ay * bx + az * bw,
        aw * bw - ax * bx - ay * by - az * bz,
    ]
}

fn rotate(q: Quat, v: Vec3) -> Vec3 {
    let u = [q[0], q[1], q[2]];
    let cross = |a: Vec3, b: Vec3| {
        [
            a[1] * b[2] - a[2] * b[1],
            a[2] * b[0] - a[0] * b[2],
            a[0] * b[1] - a[1] * b[0],
        ]
    };
    let t = scale(cross(u, v), 2.0);
    add(add(v, scale(t, q[3])), cross(u, t))
}

fn normalize(q: Quat) -> Option<Quat> {
    let length = (q[0] * q[0] + q[1] * q[1] + q[2] * q[2] + q[3] * q[3]).sqrt();
    (length.is_finite() && length > 1e-6)
        .then(|| [q[0] / length, q[1] / length, q[2] / length, q[3] / length])
}

fn dot(a: Quat, b: Quat) -> f32 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2] + a[3] * b[3]
}

fn angle_between(a: Quat, b: Quat) -> f32 {
    match (normalize(a), normalize(b)) {
        (Some(a), Some(b)) => 2.0 * dot(a, b).abs().clamp(0.0, 1.0).acos(),
        _ => 0.0,
    }
}

fn slerp(a: Quat, b: Quat, t: f32) -> Quat {
    let (Some(a), Some(mut b)) = (normalize(a), normalize(b)) else {
        return b;
    };
    let mut cosine = dot(a, b);
    if cosine < 0.0 {
        b = [-b[0], -b[1], -b[2], -b[3]];
        cosine = -cosine;
    }
    let (wa, wb) = if cosine > 0.9995 {
        (1.0 - t, t)
    } else {
        let angle = cosine.clamp(-1.0, 1.0).acos();
        let sin = angle.sin();
        (((1.0 - t) * angle).sin() / sin, (t * angle).sin() / sin)
    };
    normalize([
        wa * a[0] + wb * b[0],
        wa * a[1] + wb * b[1],
        wa * a[2] + wb * b[2],
        wa * a[3] + wb * b[3],
    ])
    .unwrap_or(b)
}

#[cfg(test)]
mod tests {
    use super::*;

    const L: usize = 0;
    const R: usize = 1;

    fn ms(value: u64) -> Duration {
        Duration::from_millis(value)
    }

    fn head_at(position: Vec3, yaw: f32) -> PoseSample {
        PoseSample {
            pose: Pose {
                position,
                orientation: yaw_quat(yaw),
                ..Pose::IDENTITY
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

    fn tracked(position: Vec3) -> PoseSample {
        PoseSample {
            pose: Pose {
                position,
                orientation: [0.0, 0.0, 0.0, 1.0],
                linear_velocity: [0.1, 0.0, 0.0],
                angular_velocity: [0.0, 0.2, 0.0],
            },
            validity: PoseValidity {
                position: PoseComponentState::Tracked,
                orientation: PoseComponentState::Tracked,
                linear_velocity_valid: true,
                angular_velocity_valid: true,
            },
            predicted: true,
        }
    }

    /// Meta's IMU extrapolation: position valid but not tracked, with a velocity.
    fn extrapolated(position: Vec3) -> PoseSample {
        let mut sample = tracked(position);
        sample.validity.position = PoseComponentState::Valid;
        sample.pose.linear_velocity = [3.0, 0.0, 0.0];
        sample
    }

    /// Invalid position: the Quest canonicalises it to the origin.
    fn invalid_position() -> PoseSample {
        let mut sample = tracked([0.0; 3]);
        sample.validity.position = PoseComponentState::Invalid;
        sample.validity.orientation = PoseComponentState::Invalid;
        sample.pose.orientation = QUAT_IDENTITY;
        sample
    }

    fn guard() -> ControllerGuard {
        let mut guard = ControllerGuard::new();
        guard.set_enabled(true);
        guard.update_head(&head_at([0.0, 1.6, 0.0], 0.0));
        guard
    }

    fn assert_close(a: Vec3, b: Vec3, eps: f32) {
        assert!(distance(a, b) <= eps, "{a:?} vs {b:?}");
    }

    fn assert_held(sample: &PoseSample) {
        assert_eq!(sample.validity.position, PoseComponentState::Valid);
        assert!(!sample.validity.linear_velocity_valid);
        assert!(!sample.validity.angular_velocity_valid || sample.is_long_hold());
        assert_eq!(sample.pose.linear_velocity, [0.0; 3]);
        assert_eq!(sample.pose.angular_velocity, [0.0; 3]);
    }

    #[test]
    fn disabled_is_a_bit_identical_passthrough() {
        let mut off = ControllerGuard::new();
        off.update_head(&head_at([0.0, 1.6, 0.0], 0.0));
        let mut nan = tracked([0.0; 3]);
        nan.pose.position[1] = f32::NAN;
        let samples = [
            tracked([0.2, 1.2, -0.3]),
            extrapolated([5.0, 1.0, 1.0]),
            invalid_position(),
            nan,
        ];
        for (i, sample) in samples.into_iter().enumerate() {
            for connected in [true, false] {
                let out = off.filter(i % 2, ms(i as u64 * 11), connected, sample);
                let bits = |s: &PoseSample| {
                    s.pose
                        .position
                        .into_iter()
                        .chain(s.pose.orientation)
                        .chain(s.pose.linear_velocity)
                        .chain(s.pose.angular_velocity)
                        .map(f32::to_bits)
                        .collect::<Vec<_>>()
                };
                assert_eq!(bits(&out), bits(&sample));
                assert_eq!(out.validity, sample.validity);
                assert_eq!(out.predicted, sample.predicted);
            }
        }
    }

    #[test]
    fn toggling_drops_history() {
        let mut g = guard();
        g.filter(L, ms(0), true, tracked([0.0, 1.2, -0.4]));
        g.set_enabled(false);
        g.set_enabled(true);
        g.update_head(&head_at([0.0, 1.6, 0.0], 0.0));
        // No good sample since re-enabling: nothing to hold, input passes through.
        let out = g.filter(L, ms(20), true, extrapolated([9.0, 1.0, 0.0]));
        assert_eq!(out.pose.position, [9.0, 1.0, 0.0]);
    }

    #[test]
    fn tracked_samples_pass_through_unchanged() {
        let mut g = guard();
        for i in 0..5 {
            let sample = tracked([0.01 * i as f32, 1.2, -0.4]);
            assert_eq!(g.filter(L, ms(i * 11), true, sample), sample);
        }
    }

    #[test]
    fn short_loss_holds_the_pose_then_resumes_without_easing() {
        let mut g = guard();
        let good = tracked([0.3, 1.2, -0.4]);
        g.filter(R, ms(0), true, good);
        // Extrapolated position flying away at 3 m/s.
        for i in 1..=9 {
            let flying = extrapolated([0.3 + 0.03 * i as f32 * 3.0, 1.2, -0.4]);
            let out = g.filter(R, ms(i * 11), true, flying);
            assert_close(out.pose.position, good.pose.position, 1e-4);
            assert_held(&out);
            assert!(!out.is_long_hold());
            // Orientation is live while valid.
            assert_eq!(out.pose.orientation, flying.pose.orientation);
            assert_eq!(out.validity.orientation, PoseComponentState::Tracked);
        }
        // Back within 0.2 m: straight through, bit-for-bit.
        let back = tracked([0.35, 1.2, -0.4]);
        assert_eq!(g.filter(R, ms(120), true, back), back);
        let next = tracked([0.36, 1.2, -0.4]);
        assert_eq!(g.filter(R, ms(131), true, next), next);
    }

    #[test]
    fn invalid_position_is_held_instead_of_jumping_to_the_origin() {
        let mut g = guard();
        let good = tracked([-0.25, 1.3, -0.35]);
        g.filter(L, ms(0), true, good);
        let out = g.filter(L, ms(11), true, invalid_position());
        assert_close(out.pose.position, good.pose.position, 1e-4);
        assert_held(&out);
        // Orientation invalid too: frozen relative to the head, not identity-garbage.
        assert_eq!(out.validity.orientation, PoseComponentState::Valid);
        assert!(out.pose.has_normalized_orientation(1e-3));
    }

    #[test]
    fn long_loss_marks_the_hold_after_two_seconds_and_keeps_holding() {
        let mut g = guard();
        let good = tracked([0.3, 1.2, -0.4]);
        g.filter(R, ms(0), true, good);
        let at_start = g.filter(R, ms(100), true, invalid_position());
        assert!(!at_start.is_long_hold());
        let before = g.filter(R, ms(100 + 1_990), true, invalid_position());
        assert!(!before.is_long_hold());
        let after = g.filter(R, ms(100 + 2_010), true, invalid_position());
        assert!(after.is_long_hold());
        assert_eq!(after.validity.position, PoseComponentState::Valid);
        assert_close(after.pose.position, good.pose.position, 1e-4);
        // A marked hold is still never a live-tracked sample.
        assert!(!after.validity.linear_velocity_valid);
        // Recovery clears the marker.
        let back = tracked([0.3, 1.2, -0.4]);
        assert_eq!(g.filter(R, ms(3_000), true, back), back);
    }

    #[test]
    fn a_six_metres_per_second_jump_is_rejected() {
        let mut g = guard();
        let good = tracked([0.3, 1.2, -0.4]);
        g.filter(R, ms(0), true, good);
        // 0.6 m in 50 ms = 12 m/s although the flag still says Tracked.
        let glitch = tracked([0.9, 1.2, -0.4]);
        let out = g.filter(R, ms(50), true, glitch);
        assert_close(out.pose.position, good.pose.position, 1e-4);
        assert_held(&out);
        // 0.2 m in 50 ms = 4 m/s is fine.
        let mut g = guard();
        g.filter(R, ms(0), true, good);
        let fast = tracked([0.5, 1.2, -0.4]);
        assert_eq!(g.filter(R, ms(50), true, fast), fast);
    }

    #[test]
    fn a_real_relocation_is_accepted_once_the_history_is_stale() {
        let mut g = guard();
        g.filter(R, ms(0), true, tracked([0.3, 1.2, -0.4]));
        let far = tracked([0.9, 1.2, -0.4]);
        assert_close(
            g.filter(R, ms(50), true, far).pose.position,
            [0.3, 1.2, -0.4],
            1e-4,
        );
        // Past MAX_GAP_S the speed gate stops applying and the hand eases over.
        let out = g.filter(R, ms(300), true, far);
        assert_close(out.pose.position, [0.3, 1.2, -0.4], 1e-4);
        let out = g.filter(R, ms(300 + 200), true, far);
        assert_eq!(out, far);
    }

    #[test]
    fn reach_is_clamped_radially_to_one_metre() {
        let mut g = guard();
        // 1.3 m in front of the head, valid and tracked.
        let far = tracked([0.0, 1.6, -1.3]);
        g.filter(R, ms(0), true, far);
        let out = g.filter(R, ms(11), true, invalid_position());
        let head = [0.0, 1.6, 0.0];
        assert!((distance(out.pose.position, head) - MAX_REACH_M).abs() < 1e-4);
        // Radial: the direction from the head is preserved.
        assert_close(out.pose.position, [0.0, 1.6, -1.0], 1e-4);
        // Inside the reach is left alone.
        let mut g = guard();
        g.filter(R, ms(0), true, tracked([0.0, 1.6, -0.8]));
        let out = g.filter(R, ms(11), true, invalid_position());
        assert_close(out.pose.position, [0.0, 1.6, -0.8], 1e-4);
    }

    #[test]
    fn the_hold_follows_the_body() {
        let mut g = guard();
        g.filter(R, ms(0), true, tracked([0.3, 1.3, -0.4]));
        g.filter(R, ms(11), true, invalid_position());
        // The user walks 1 m along +X.
        g.update_head(&head_at([1.0, 1.6, 0.0], 0.0));
        let walked = g.filter(R, ms(22), true, invalid_position());
        assert_close(walked.pose.position, [1.3, 1.3, -0.4], 1e-4);
        // The user turns 90 degrees left (yaw +pi/2): the hand swings with the body.
        g.update_head(&head_at([0.0, 1.6, 0.0], std::f32::consts::FRAC_PI_2));
        let turned = g.filter(R, ms(33), true, invalid_position());
        // Offset (0.3, -0.3, -0.4) rotated by +90 degrees about Y is (-0.4, -0.3, -0.3).
        assert_close(turned.pose.position, [-0.4, 1.3, -0.3], 1e-4);
    }

    #[test]
    fn the_orientation_freezes_with_the_body_when_it_is_invalid() {
        let mut g = guard();
        g.filter(R, ms(0), true, tracked([0.3, 1.3, -0.4]));
        let before = g.filter(R, ms(11), true, invalid_position());
        g.update_head(&head_at([0.0, 1.6, 0.0], std::f32::consts::FRAC_PI_2));
        let after = g.filter(R, ms(22), true, invalid_position());
        let turn = angle_between(before.pose.orientation, after.pose.orientation);
        assert!((turn - std::f32::consts::FRAC_PI_2).abs() < 1e-3, "{turn}");
    }

    #[test]
    fn recovery_far_from_the_hold_eases_in_over_150_ms_without_a_jump() {
        let mut g = guard();
        let held_at = [0.3, 1.2, -0.4];
        g.filter(R, ms(0), true, tracked(held_at));
        g.filter(R, ms(11), true, invalid_position());
        // Tracking returns 0.6 m away, outside the 0.2 m pass-through.
        let real = tracked([0.3, 1.2, -1.0]);
        let first = g.filter(R, ms(1_000), true, real);
        assert_close(first.pose.position, held_at, 1e-4);
        assert!(!first.validity.linear_velocity_valid);
        assert_eq!(first.pose.linear_velocity, [0.0; 3]);
        let mut previous = first.pose.position[2];
        for step in 1..14 {
            let out = g.filter(R, ms(1_000 + step * 10), true, real);
            let z = out.pose.position[2];
            assert!(z < previous, "monotonic ease towards -1.0: {z} {previous}");
            assert!(previous - z < 0.12, "no jump between frames");
            previous = z;
            if step == 7 {
                // 70 ms of 150 ms: 0.6 m * 0.467 towards the real pose.
                assert_close(out.pose.position, [0.3, 1.2, -0.68], 0.01);
            }
        }
        // After 150 ms the real sample is delivered untouched.
        assert_eq!(g.filter(R, ms(1_150), true, real), real);
        assert_eq!(g.filter(R, ms(1_161), true, real), real);
    }

    #[test]
    fn ease_in_blends_orientation_when_the_live_hold_orientation_differs() {
        let mut g = guard();
        let mut last = tracked([0.3, 1.2, -0.4]);
        let half = 0.6_f32;
        last.pose.orientation = [0.0, 0.0, half.sin(), half.cos()];
        g.filter(R, ms(0), true, last);
        // Orientation invalid during the hold, so it is frozen at the last one.
        g.filter(R, ms(11), true, invalid_position());
        let mut real = tracked([0.3, 1.2, -1.0]);
        real.pose.orientation = QUAT_IDENTITY;
        let first = g.filter(R, ms(1_000), true, real);
        assert!(angle_between(first.pose.orientation, last.pose.orientation) < 1e-3);
        let mid = g.filter(R, ms(1_075), true, real);
        let to_real = angle_between(mid.pose.orientation, real.pose.orientation);
        assert!((to_real - 0.6).abs() < 0.05, "{to_real}");
        assert!(mid.pose.has_normalized_orientation(1e-3));
    }

    #[test]
    fn loss_while_easing_holds_the_current_blend() {
        let mut g = guard();
        g.filter(R, ms(0), true, tracked([0.3, 1.2, -0.4]));
        g.filter(R, ms(11), true, invalid_position());
        let real = tracked([0.3, 1.2, -1.0]);
        g.filter(R, ms(1_000), true, real);
        let blend = g.filter(R, ms(1_075), true, real);
        let lost = g.filter(R, ms(1_086), true, invalid_position());
        assert_close(lost.pose.position, blend.pose.position, 1e-4);
        assert_held(&lost);
    }

    #[test]
    fn an_invalid_head_uses_the_last_good_one() {
        let mut g = guard();
        g.filter(R, ms(0), true, tracked([0.3, 1.3, -0.4]));
        let mut bad = head_at([5.0, 5.0, 5.0], 1.0);
        bad.validity.position = PoseComponentState::Invalid;
        bad.validity.orientation = PoseComponentState::Invalid;
        g.update_head(&bad);
        let out = g.filter(R, ms(11), true, invalid_position());
        assert_close(out.pose.position, [0.3, 1.3, -0.4], 1e-4);
        let mut nan = head_at([0.0, 1.6, 0.0], 0.0);
        nan.pose.position[0] = f32::NAN;
        g.update_head(&nan);
        let out = g.filter(R, ms(22), true, invalid_position());
        assert_close(out.pose.position, [0.3, 1.3, -0.4], 1e-4);
    }

    #[test]
    fn without_any_head_the_sample_is_only_sanitised() {
        let mut g = ControllerGuard::new();
        g.set_enabled(true);
        let sample = extrapolated([2.0, 1.0, 0.0]);
        assert_eq!(g.filter(R, ms(0), true, sample), sample);
        let mut nan = tracked([0.0; 3]);
        nan.pose.position[0] = f32::INFINITY;
        let out = g.filter(R, ms(10), true, nan);
        assert!(out.pose.is_finite());
        assert_eq!(out.validity, PoseValidity::INVALID);
    }

    #[test]
    fn reconnect_and_disconnect_reset_the_controller() {
        let mut g = guard();
        let good = tracked([0.3, 1.2, -0.4]);
        g.filter(R, ms(0), true, good);
        g.filter(R, ms(11), true, invalid_position());
        // Disconnected: passed through untouched and the history is gone.
        let gone = disconnected_sample();
        assert_eq!(g.filter(R, ms(22), false, gone), gone);
        // Reconnected and immediately not tracked: there is no anchor to hold.
        let out = g.filter(R, ms(33), true, extrapolated([4.0, 1.0, 0.0]));
        assert_eq!(out.pose.position, [4.0, 1.0, 0.0]);
        // A new good sample starts a new history; the other controller is unaffected.
        g.filter(L, ms(40), true, tracked([-0.3, 1.2, -0.4]));
        g.filter(R, ms(40), true, tracked([0.2, 1.1, -0.3]));
        let held = g.filter(R, ms(51), true, invalid_position());
        assert_close(held.pose.position, [0.2, 1.1, -0.3], 1e-4);
        let left = g.filter(L, ms(51), true, tracked([-0.31, 1.2, -0.4]));
        assert_eq!(left.validity.position, PoseComponentState::Tracked);
        g.reset();
        let out = g.filter(R, ms(60), true, extrapolated([4.0, 1.0, 0.0]));
        assert_eq!(out.pose.position, [4.0, 1.0, 0.0], "no head after reset");
    }

    fn disconnected_sample() -> PoseSample {
        PoseSample {
            pose: Pose::IDENTITY,
            validity: PoseValidity::INVALID,
            predicted: false,
        }
    }

    #[test]
    fn non_finite_samples_are_never_published_and_are_held() {
        let mut g = guard();
        let good = tracked([0.3, 1.2, -0.4]);
        g.filter(R, ms(0), true, good);
        for corrupt in [
            |s: &mut PoseSample| s.pose.position[0] = f32::NAN,
            |s: &mut PoseSample| s.pose.orientation[3] = f32::INFINITY,
            |s: &mut PoseSample| s.pose.linear_velocity[1] = f32::NAN,
        ] {
            let mut bad = tracked([0.3, 1.2, -0.4]);
            corrupt(&mut bad);
            let out = g.filter(R, ms(11), true, bad);
            assert!(out.pose.is_finite());
            assert_close(out.pose.position, good.pose.position, 1e-4);
            assert_held(&out);
            // The corrupt orientation was not used: the frozen one is normalised.
            assert!(out.pose.has_normalized_orientation(1e-3));
        }
        // Valid data afterwards resumes.
        let next = tracked([0.31, 1.2, -0.4]);
        assert_eq!(g.filter(R, ms(40), true, next), next);
    }

    #[test]
    fn yaw_frame_is_stable_when_looking_straight_down_or_up() {
        let mut g = guard();
        let pitch_down = |yaw: f32| {
            let half = -std::f32::consts::FRAC_PI_2 * 0.5;
            let pitch = [half.sin(), 0.0, 0.0, half.cos()];
            let mut head = head_at([0.0, 1.6, 0.0], yaw);
            head.pose.orientation = mul(yaw_quat(yaw), pitch);
            head
        };
        g.update_head(&pitch_down(0.7));
        let yaw = g.last_yaw;
        assert!((yaw - 0.7).abs() < 1e-3, "{yaw}");
    }

    #[test]
    fn reset_clears_last_yaw_and_invalid_orientation_does_not_clobber_anchor() {
        let mut g = guard();
        let half = 0.5_f32;
        let rot = [0.0, half.sin(), 0.0, half.cos()];
        let mut first = tracked([0.3, 1.2, -0.4]);
        first.pose.orientation = rot;
        g.filter(R, ms(0), true, first);

        // Next sample has tracked position but invalid/unnormalized orientation:
        // must not overwrite the previously anchored orientation.
        let mut bad_ori = tracked([0.31, 1.2, -0.4]);
        bad_ori.pose.orientation = [0.0; 4];
        bad_ori.validity.orientation = PoseComponentState::Invalid;
        g.filter(R, ms(11), true, bad_ori);

        // Subsequent full loss keeps the valid anchored orientation from `first`.
        let held = g.filter(R, ms(22), true, invalid_position());
        assert!(angle_between(held.pose.orientation, rot) < 1e-3);
        assert!(held.pose.has_normalized_orientation(1e-3));

        // Reset also clears last_yaw.
        g.update_head(&head_at([0.0, 1.6, 0.0], 1.1));
        assert!((g.last_yaw - 1.1).abs() < 1e-4);
        g.reset();
        assert_eq!(g.last_yaw, 0.0);
    }
}
