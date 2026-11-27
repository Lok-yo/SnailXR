//! Light, always-on smoothing of the desktop lasers (plan
//! `docs/plans/LASER_MOUSE_SMOOTHING_PLAN.md`).
//!
//! A human hand is never still: 0.1–0.3° of tremor is 3–10 px on a desktop
//! screen at arm's length. A One Euro filter (Casiez et al., 2012) on the
//! laser **direction** removes it while the hand is nearly still and gets out
//! of the way as soon as it moves, so the cursor never feels heavy. The
//! direction (not the desktop UV) is filtered so the beam, the cursor, the
//! keyboard and the screen grab all use the same ray.
//!
//! There is no setting to turn it off, so it stays deliberately light.

use snail_core::ReferenceSpaceGeneration;
use snail_openxr_client::{OverlayFrameInput, RigidPose};

use super::geometry::{self, Quat, Vec3};

/// Cut-off with the hand still (Hz): removes tremor.
const MIN_CUTOFF_HZ: f32 = 1.5;
/// Cut-off added per degree per second of laser speed (Hz).
const BETA_HZ_PER_DEG_S: f32 = 0.7;
/// Cut-off of the speed estimate itself (Hz).
const D_CUTOFF_HZ: f32 = 1.0;
/// Longest frame step trusted; longer gaps start over (menu was open, the
/// session paused, the controller slept).
const STALE_S: f64 = 0.1;
/// Shortest frame step differentiated; sub-0.1 ms duplicates keep the last
/// filtered direction without risking `1 / dt` overflow or `NaN`.
const MIN_DT_S: f64 = 1e-4;
/// A jump this large in one frame is a tracking glitch or a teleport, not a
/// hand: follow it at once.
const SNAP_RAD: f32 = 25.0 * core::f32::consts::PI / 180.0;

#[derive(Clone, Copy, Debug, PartialEq)]
struct State {
    raw: Vec3,
    direction: Vec3,
    /// Smoothed velocity of the raw direction (rad/s as a vector). Signed, so a
    /// back-and-forth tremor averages out instead of raising the cut-off.
    velocity: Vec3,
    time_s: f64,
    generation: ReferenceSpaceGeneration,
}

/// One Euro filter on one hand's laser direction.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct AimFilter {
    state: Option<State>,
}

impl AimFilter {
    pub(crate) fn reset(&mut self) {
        self.state = None;
    }

    /// Returns `aim` turned towards the filtered direction (position and roll
    /// are kept).
    pub(crate) fn filter(
        &mut self,
        aim: RigidPose,
        now_s: f64,
        generation: ReferenceSpaceGeneration,
    ) -> RigidPose {
        if !now_s.is_finite() {
            self.reset();
            return aim;
        }
        let Some(raw) = geometry::normalize(geometry::rotate(aim.orientation, [0.0, 0.0, -1.0]))
        else {
            self.reset();
            return aim;
        };
        let start = State {
            raw,
            direction: raw,
            velocity: [0.0; 3],
            time_s: now_s,
            generation,
        };
        let Some(prev) = self.state else {
            self.state = Some(start);
            return aim;
        };
        let dt = now_s - prev.time_s;
        let angle = geometry::angle_between(prev.direction, raw);
        if prev.generation != generation
            || !dt.is_finite()
            || dt < 0.0
            || dt > STALE_S
            || !angle.is_finite()
            || angle > SNAP_RAD
        {
            self.state = Some(start);
            return aim;
        }
        if dt < MIN_DT_S {
            // Same or sub-0.1 ms display time: keep the last output without dividing by ~0.
            return turn_towards(aim, raw, prev.direction);
        }
        let dt = dt as f32;
        let raw_velocity = geometry::scale(geometry::sub(raw, prev.raw), 1.0 / dt);
        let velocity = geometry::lerp_vec3(prev.velocity, raw_velocity, smoothing(D_CUTOFF_HZ, dt));
        if !velocity.iter().all(|c| c.is_finite()) {
            self.state = Some(start);
            return aim;
        }
        let speed = geometry::length(velocity).to_degrees();
        let cutoff = MIN_CUTOFF_HZ + BETA_HZ_PER_DEG_S * speed;
        let alpha = smoothing(cutoff, dt);
        let direction =
            geometry::normalize(geometry::lerp_vec3(prev.direction, raw, alpha)).unwrap_or(raw);
        self.state = Some(State {
            raw,
            direction,
            velocity,
            time_s: now_s,
            generation,
        });
        turn_towards(aim, raw, direction)
    }
}

/// Both hands' filters for the desktop lasers.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct DesktopAimFilter {
    hands: [AimFilter; 2],
}

impl DesktopAimFilter {
    pub(crate) fn reset(&mut self) {
        for filter in &mut self.hands {
            filter.reset();
        }
    }

    /// `input` with each located aim pose smoothed; hands without a pose (or
    /// an unfocused session) start over.
    pub(crate) fn smooth(&mut self, input: &OverlayFrameInput) -> OverlayFrameInput {
        let mut smoothed = *input;
        let now_s = input.display_time.as_nanos() as f64 * 1e-9;
        for (filter, aim) in self.hands.iter_mut().zip(smoothed.aim.iter_mut()) {
            match aim.as_mut().filter(|_| input.focused) {
                Some(aim) => *aim = filter.filter(*aim, now_s, input.reference_space_generation),
                None => filter.reset(),
            }
        }
        smoothed
    }
}

/// Exponential smoothing factor of a first-order low-pass at `cutoff_hz`.
fn smoothing(cutoff_hz: f32, dt: f32) -> f32 {
    let tau = 1.0 / (2.0 * core::f32::consts::PI * cutoff_hz.max(1e-3));
    1.0 / (1.0 + tau / dt)
}

/// `aim` rotated by the shortest rotation taking `from` onto `to`.
fn turn_towards(aim: RigidPose, from: Vec3, to: Vec3) -> RigidPose {
    let Some(turn) = shortest_rotation(from, to) else {
        return aim;
    };
    RigidPose {
        position: aim.position,
        orientation: geometry::mul_quat(turn, aim.orientation),
    }
}

/// Unit quaternion rotating unit vector `from` onto unit vector `to`
/// (`None` for opposite vectors, which the snap threshold rules out).
fn shortest_rotation(from: Vec3, to: Vec3) -> Option<Quat> {
    let axis = geometry::cross(from, to);
    let w = 1.0 + geometry::dot(from, to);
    let q = [axis[0], axis[1], axis[2], w];
    let len = (q[0] * q[0] + q[1] * q[1] + q[2] * q[2] + q[3] * q[3]).sqrt();
    (len.is_finite() && len > 1e-6 && w > 1e-6).then(|| q.map(|c| c / len))
}

#[cfg(test)]
mod tests {
    use super::*;

    const GEN: ReferenceSpaceGeneration = ReferenceSpaceGeneration::INITIAL;

    /// Aim yawed by `yaw` and pitched by `pitch` degrees, rolled by `roll`.
    fn aim(yaw: f32, pitch: f32, roll: f32) -> RigidPose {
        let q = geometry::mul_quat(
            geometry::yaw_rotation(yaw.to_radians()),
            geometry::mul_quat(
                geometry::pitch_rotation(pitch.to_radians()),
                [
                    0.0,
                    0.0,
                    (roll.to_radians() * 0.5).sin(),
                    (roll.to_radians() * 0.5).cos(),
                ],
            ),
        );
        RigidPose {
            position: [0.1, 1.3, -0.2],
            orientation: q,
        }
    }

    fn direction(pose: RigidPose) -> Vec3 {
        geometry::rotate(pose.orientation, [0.0, 0.0, -1.0])
    }

    /// Degrees between two poses' lasers.
    fn off(a: RigidPose, b: RigidPose) -> f32 {
        geometry::angle_between(direction(a), direction(b)).to_degrees()
    }

    /// Yaw (°) of a pose's laser.
    fn yaw_of(pose: RigidPose) -> f32 {
        let d = direction(pose);
        (-d[0]).atan2(-d[2]).to_degrees()
    }

    /// Deterministic tremor around 0.2°: three sines between 6 and 12 Hz.
    fn tremor(t: f64) -> (f32, f32) {
        let t = t as f32;
        let tau = core::f32::consts::TAU;
        let yaw = 0.12 * (tau * 6.3 * t).sin()
            + 0.09 * (tau * 9.1 * t + 1.0).sin()
            + 0.07 * (tau * 11.7 * t + 2.0).sin();
        let pitch = 0.11 * (tau * 7.2 * t + 0.5).sin()
            + 0.08 * (tau * 10.3 * t + 2.5).sin()
            + 0.06 * (tau * 5.8 * t + 4.0).sin();
        (yaw, pitch)
    }

    fn rms(values: &[f32]) -> f32 {
        (values.iter().map(|v| v * v).sum::<f32>() / values.len() as f32).sqrt()
    }

    #[test]
    fn tremor_is_mostly_removed() {
        for hz in [72.0_f64, 90.0, 120.0] {
            let mut filter = AimFilter::default();
            let still = aim(10.0, -5.0, 0.0);
            let (mut raw_dev, mut out_dev) = (Vec::new(), Vec::new());
            for k in 0..(4.0 * hz) as u32 {
                let t = f64::from(k) / hz;
                let (dy, dp) = tremor(t);
                let raw = aim(10.0 + dy, -5.0 + dp, 0.0);
                let out = filter.filter(raw, t, GEN);
                if t > 1.0 {
                    raw_dev.push(off(raw, still));
                    out_dev.push(off(out, still));
                }
            }
            let ratio = rms(&out_dev) / rms(&raw_dev);
            assert!(ratio <= 0.4, "{hz} Hz: tremor kept {:.0} %", ratio * 100.0);
        }
    }

    #[test]
    fn moving_lasers_barely_lag_and_do_not_overshoot() {
        let hz = 72.0_f64;
        for speed in [5.0_f32, 30.0, 120.0] {
            let mut filter = AimFilter::default();
            let mut yaw = -20.0_f32;
            let mut out;
            let move_frames = (40.0 / speed * hz as f32) as u32;
            for k in 0..move_frames {
                let t = f64::from(k) / hz;
                yaw = -20.0 + speed * t as f32;
                let raw = aim(yaw, 0.0, 0.0);
                out = filter.filter(raw, t, GEN);
                if t > 0.3 {
                    let lag = off(out, raw);
                    assert!(lag <= 0.3, "{speed} °/s lags {lag:.3}° at {t:.2} s");
                }
            }
            // Stop: settles within 150 ms and never passes the target.
            let target = aim(yaw, 0.0, 0.0);
            let stop = f64::from(move_frames) / hz;
            for k in 0..30 {
                let t = stop + f64::from(k) / hz;
                out = filter.filter(target, t, GEN);
                assert!(yaw_of(out) <= yaw + 0.01, "{speed} °/s overshoots");
                if t - stop >= 0.15 {
                    assert!(off(out, target) < 0.05, "{speed} °/s settles slowly");
                }
            }
        }
    }

    #[test]
    fn the_start_of_a_quick_flick_is_not_sluggish() {
        // From rest to 90 °/s: within 100 ms the lag is under 1° (≈32 px on
        // the default VRChat screen), and gone shortly after.
        let hz = 90.0_f64;
        let mut filter = AimFilter::default();
        for k in 0..45 {
            filter.filter(aim(0.0, 0.0, 0.0), f64::from(k) / hz, GEN);
        }
        let start = 45.0 / hz;
        for k in 1..60 {
            let t = start + f64::from(k) / hz;
            let raw = aim(90.0 * (t - start) as f32, 0.0, 0.0);
            let lag = off(filter.filter(raw, t, GEN), raw);
            if t - start >= 0.1 {
                assert!(lag < 1.0, "lag {lag:.2}° after {:.0} ms", (t - start) * 1e3);
            }
        }
    }

    #[test]
    fn position_and_roll_are_kept() {
        let mut filter = AimFilter::default();
        filter.filter(aim(0.0, 0.0, 30.0), 0.0, GEN);
        let raw = aim(0.4, 0.2, 30.0);
        let out = filter.filter(raw, 1.0 / 72.0, GEN);
        assert_eq!(out.position, raw.position);
        let up = |pose: RigidPose| geometry::rotate(pose.orientation, [0.0, 1.0, 0.0]);
        let roll_change = geometry::angle_between(up(out), up(raw)).to_degrees();
        assert!(roll_change < 0.5, "{roll_change}");
        assert!(off(out, raw) > 0.0);
    }

    #[test]
    fn glitches_and_gaps_start_over() {
        let mut filter = AimFilter::default();
        filter.filter(aim(0.0, 0.0, 0.0), 0.0, GEN);
        filter.filter(aim(0.2, 0.0, 0.0), 0.014, GEN);
        // A 40° jump in one frame is followed at once.
        let jump = aim(40.0, 0.0, 0.0);
        assert!(off(filter.filter(jump, 0.028, GEN), jump) < 1e-3);
        // A gap longer than STALE_S.
        let later = aim(45.0, 0.0, 0.0);
        assert!(off(filter.filter(later, 0.5, GEN), later) < 1e-3);
        // A recenter.
        let recentered = aim(46.0, 0.0, 0.0);
        let next_gen = GEN.checked_next().unwrap();
        assert!(off(filter.filter(recentered, 0.514, next_gen), recentered) < 1e-3);
    }

    #[test]
    fn bad_time_steps_never_produce_nan() {
        let mut filter = AimFilter::default();
        filter.filter(aim(0.0, 0.0, 0.0), 1.0, GEN);
        for t in [1.0, 0.9, f64::NAN, f64::INFINITY, 1.01] {
            let out = filter.filter(aim(0.3, 0.1, 0.0), t, GEN);
            assert!(out.orientation.iter().all(|c| c.is_finite()), "{t}");
        }
    }

    #[test]
    fn desktop_filter_resets_hands_that_lose_tracking() {
        let mut desktop = DesktopAimFilter::default();
        let mut frame = OverlayFrameInput {
            display_time: snail_core::TimestampNs::new(snail_core::ClockDomain::Headset, 0),
            reference_space_generation: GEN,
            focused: true,
            head: None,
            aim: [Some(aim(0.0, 0.0, 0.0)), Some(aim(0.0, 0.0, 0.0))],
            inputs: [None; 2],
            display_refresh: snail_openxr_client::DisplayRefresh::new(72.0, &[72.0]),
            desktop_shape: None,
            grip: [None; 2],
            goo_available: false,
            opacity_available: true,
        };
        desktop.smooth(&frame);
        frame.display_time =
            snail_core::TimestampNs::new(snail_core::ClockDomain::Headset, 14_000_000);
        frame.aim = [None, Some(aim(0.5, 0.0, 0.0))];
        let out = desktop.smooth(&frame);
        assert!(out.aim[0].is_none());
        assert!(
            off(out.aim[1].unwrap(), aim(0.5, 0.0, 0.0)) > 0.1,
            "right hand smoothed"
        );
        // The left hand comes back: its first pose passes through.
        frame.display_time =
            snail_core::TimestampNs::new(snail_core::ClockDomain::Headset, 28_000_000);
        frame.aim = [Some(aim(3.0, 0.0, 0.0)), Some(aim(0.5, 0.0, 0.0))];
        let out = desktop.smooth(&frame);
        assert!(off(out.aim[0].unwrap(), aim(3.0, 0.0, 0.0)) < 1e-3);
    }

    #[test]
    fn tiny_and_subnormal_dt_do_not_freeze_or_poison_velocity() {
        let mut filter = AimFilter::default();
        let mut t = 1.0_f64;
        filter.filter(aim(0.0, 0.0, 0.0), t, GEN);

        // Subnormal and microsecond steps must not divide by zero or poison velocity.
        t += 1e-45_f64;
        let out_sub = filter.filter(aim(0.05, 0.0, 0.0), t, GEN);
        assert!(out_sub.orientation.iter().all(|c| c.is_finite()));

        t += 1e-6_f64;
        let out_micro = filter.filter(aim(0.10, 0.0, 0.0), t, GEN);
        assert!(out_micro.orientation.iter().all(|c| c.is_finite()));

        // Moving 2° over several normal 72 Hz frames must track without getting stuck.
        let dt = 1.0 / 72.0;
        let mut last = out_micro;
        for k in 1..=20 {
            t += dt;
            let yaw = 0.1 + 2.0 * (k as f32 / 20.0);
            last = filter.filter(aim(yaw, 0.0, 0.0), t, GEN);
            assert!(last.orientation.iter().all(|c| c.is_finite()));
        }
        assert!(
            off(last, aim(2.1, 0.0, 0.0)) < 0.3,
            "filter froze after tiny dt: lag {:.3}°",
            off(last, aim(2.1, 0.0, 0.0))
        );
    }

    #[test]
    fn non_finite_initial_time_does_not_poison_state() {
        let mut filter = AimFilter::default();
        let first = filter.filter(aim(1.0, 0.0, 0.0), f64::NAN, GEN);
        assert!(first.orientation.iter().all(|c| c.is_finite()));

        // Next valid samples initialize cleanly and track normally.
        let second = filter.filter(aim(1.0, 0.0, 0.0), 1.0, GEN);
        assert!(off(second, aim(1.0, 0.0, 0.0)) < 1e-3);
        let third = filter.filter(aim(1.5, 0.0, 0.0), 1.0 + 1.0 / 72.0, GEN);
        assert!(third.orientation.iter().all(|c| c.is_finite()));
        assert!(yaw_of(third) > 1.0 && yaw_of(third) <= 1.5);
    }
}
