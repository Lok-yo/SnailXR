//! Synthetic 6DoF headset and Touch Plus controller motion/input generator.

use snail_core::{
    touch_plus_buttons, ControllerId, ControllerPoseSample, Pose, PoseComponentState, PoseSample,
    PoseValidity, ReferenceSpaceGeneration, TimestampNs, TrackingSnapshot,
};
use snail_protocol::{ControllerState, PoseFlags, Sequence, TrackedPose, TrackingPacket};

/// Logical Touch Plus pressed bits packed into wire `u32` via [`touch_plus_buttons`].
pub const BTN_A_X: u16 = touch_plus_buttons::A as u16;
pub const BTN_B_Y: u16 = touch_plus_buttons::B as u16;
pub const BTN_THUMBSTICK: u16 = touch_plus_buttons::THUMBSTICK_CLICK as u16;
pub const BTN_MENU: u16 = touch_plus_buttons::MENU as u16;

/// Predefined head + hand motion waveforms.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MotionPattern {
    Static,
    Figure8,
    HeadBob,
    FastYaw,
    Orbit,
}

impl MotionPattern {
    pub fn parse(s: &str) -> Result<Self, String> {
        match s.trim().to_ascii_lowercase().as_str() {
            "static" => Ok(Self::Static),
            "figure8" | "figure-8" => Ok(Self::Figure8),
            "headbob" | "head-bob" | "bob" => Ok(Self::HeadBob),
            "fast-yaw" | "fastyaw" | "yaw" => Ok(Self::FastYaw),
            "orbit" | "circle" => Ok(Self::Orbit),
            other => Err(format!(
                "unknown motion pattern '{other}' (expected static|figure8|headbob|fast-yaw|orbit)"
            )),
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Static => "static",
            Self::Figure8 => "figure8",
            Self::HeadBob => "headbob",
            Self::FastYaw => "fast-yaw",
            Self::Orbit => "orbit",
        }
    }
}

/// Predefined Touch Plus button / trigger / thumbstick input patterns.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum InputPattern {
    Idle,
    TriggerPulse,
    ThumbstickScroll,
    GripClick,
    Combo,
}

impl InputPattern {
    pub fn parse(s: &str) -> Result<Self, String> {
        match s.trim().to_ascii_lowercase().as_str() {
            "idle" | "none" => Ok(Self::Idle),
            "trigger" | "trigger-pulse" | "pulse" => Ok(Self::TriggerPulse),
            "scroll" | "thumbstick" | "thumbstick-scroll" => Ok(Self::ThumbstickScroll),
            "grip" | "grip-click" => Ok(Self::GripClick),
            "combo" | "all" => Ok(Self::Combo),
            other => Err(format!(
                "unknown input pattern '{other}' (expected idle|trigger|scroll|grip|combo)"
            )),
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::TriggerPulse => "trigger",
            Self::ThumbstickScroll => "scroll",
            Self::GripClick => "grip",
            Self::Combo => "combo",
        }
    }
}

/// Stateful generator emitting [`TrackingPacket`] and [`TrackingSnapshot`] samples.
#[derive(Clone, Debug)]
pub struct TrackingGenerator {
    pub pattern: MotionPattern,
    pub input_pattern: InputPattern,
    pub controllers: u8,
    pub amplitude_rad: f32,
    pub reference_space_generation: u32,
    pub paused: bool,
    pub yaw_offset_rad: f32,
    pub pitch_offset_rad: f32,
    sequence: u32,
    last_observed_ns: Option<u64>,
    elapsed_active_ns: u64,
    manual_button_override: Option<ManualControllerOverride>,
}

#[derive(Clone, Copy, Debug)]
struct ManualControllerOverride {
    controller_index: usize,
    pressed_mask: u16,
    trigger: f32,
    grip: f32,
    thumbstick: [f32; 2],
    remaining_samples: u32,
}

impl Default for TrackingGenerator {
    fn default() -> Self {
        Self::new(MotionPattern::Figure8, InputPattern::Idle, 2)
    }
}

impl TrackingGenerator {
    pub fn new(pattern: MotionPattern, input_pattern: InputPattern, controllers: u8) -> Self {
        Self {
            pattern,
            input_pattern,
            controllers: controllers.min(2),
            amplitude_rad: 0.35,
            reference_space_generation: 1,
            paused: false,
            yaw_offset_rad: 0.0,
            pitch_offset_rad: 0.0,
            sequence: 0,
            last_observed_ns: None,
            elapsed_active_ns: 0,
            manual_button_override: None,
        }
    }

    /// Bumps the reference space generation to simulate a Quest Guardian / boundary recenter.
    pub fn trigger_recenter(&mut self) -> u32 {
        self.reference_space_generation = self.reference_space_generation.saturating_add(1);
        self.reference_space_generation
    }

    /// Injects a short burst of controller input from the interactive REPL or tests.
    pub fn pulse_controller_input(
        &mut self,
        controller_index: usize,
        pressed_mask: u16,
        trigger: f32,
        grip: f32,
        thumbstick: [f32; 2],
        samples: u32,
    ) {
        self.manual_button_override = Some(ManualControllerOverride {
            controller_index: controller_index.min(1),
            pressed_mask,
            trigger: trigger.clamp(0.0, 1.0),
            grip: grip.clamp(0.0, 1.0),
            thumbstick: [
                thumbstick[0].clamp(-1.0, 1.0),
                thumbstick[1].clamp(-1.0, 1.0),
            ],
            remaining_samples: samples.max(1),
        });
    }

    pub const fn sequence(&self) -> u32 {
        self.sequence
    }

    /// Produce a protocol [`TrackingPacket`] (`pose_time` predicted and `target_display_time >= pose_time`).
    pub fn next_sample(
        &mut self,
        observed_at: TimestampNs,
        pose_time: TimestampNs,
        target_display_time: TimestampNs,
        include_generation: bool,
    ) -> TrackingPacket {
        let now_ns = observed_at.as_nanos();
        if let Some(prev_ns) = self.last_observed_ns {
            if !self.paused {
                self.elapsed_active_ns = self
                    .elapsed_active_ns
                    .saturating_add(now_ns.saturating_sub(prev_ns));
            }
        }
        self.last_observed_ns = Some(now_ns);
        let effective_t = self.elapsed_active_ns as f64 / 1_000_000_000.0;

        self.sequence = self.sequence.wrapping_add(1);
        let head_pose = self.compute_head_pose(effective_t);

        let mut wire_controllers: [Option<ControllerState>; 2] = [None, None];
        for (idx, slot) in wire_controllers
            .iter_mut()
            .enumerate()
            .take(usize::from(self.controllers.min(2)))
        {
            let cid = if idx == 0 {
                ControllerId::LEFT
            } else {
                ControllerId::RIGHT
            };
            *slot = Some(self.compute_controller(cid, idx, effective_t));
        }

        if let Some(mut over) = self.manual_button_override {
            if let Some(ref mut ctrl) = wire_controllers[over.controller_index] {
                ctrl.buttons =
                    touch_plus_buttons::pack_wire_buttons(over.pressed_mask, over.pressed_mask);
                ctrl.trigger = over.trigger;
                ctrl.grip = over.grip;
                ctrl.thumbstick = over.thumbstick;
            }
            over.remaining_samples = over.remaining_samples.saturating_sub(1);
            self.manual_button_override = if over.remaining_samples > 0 {
                Some(over)
            } else {
                None
            };
        }

        TrackingPacket {
            sequence: Sequence::new(self.sequence),
            observed_time: observed_at,
            pose_time,
            target_display_time,
            reference_space_generation: include_generation
                .then_some(self.reference_space_generation),
            head: tracked_pose(head_pose),
            controllers: wire_controllers,
        }
    }

    /// Convert a wire [`TrackingPacket`] into [`TrackingSnapshot`].
    pub fn to_tracking_snapshot(sample: &TrackingPacket) -> TrackingSnapshot {
        let validity = PoseValidity {
            position: PoseComponentState::Tracked,
            orientation: PoseComponentState::Tracked,
            linear_velocity_valid: true,
            angular_velocity_valid: true,
        };
        let head = PoseSample {
            pose: sample.head.pose,
            validity,
            predicted: true,
        };
        let mut controllers: [Option<ControllerPoseSample>; 2] = [None, None];
        for (slot, ctrl) in controllers.iter_mut().zip(sample.controllers.iter()) {
            if let Some(c) = ctrl {
                *slot = Some(ControllerPoseSample {
                    controller_id: c.controller_id,
                    pose: PoseSample {
                        pose: c.tracked_pose.pose,
                        validity,
                        predicted: true,
                    },
                });
            }
        }
        TrackingSnapshot {
            observed_time: sample.observed_time,
            pose_time: sample.pose_time,
            target_display_time: sample.target_display_time,
            reference_space_generation: sample
                .reference_space_generation
                .and_then(ReferenceSpaceGeneration::new)
                .unwrap_or(ReferenceSpaceGeneration::INITIAL),
            head,
            controllers,
        }
    }

    fn compute_head_pose(&self, t: f64) -> Pose {
        let amp = self.amplitude_rad as f64;
        let (yaw, pitch, roll, dx, dy, dz, dyaw, dpitch, droll) = match self.pattern {
            MotionPattern::Static => (0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0),
            MotionPattern::Figure8 => {
                let w = 1.4;
                let yaw = amp * (w * t).sin();
                let pitch = (amp * 0.45) * (2.0 * w * t).sin();
                let roll = 0.04 * (w * t).cos();
                let dx = 0.12 * (w * t).sin();
                let dy = 0.03 * (2.0 * w * t).cos();
                let dz = 0.06 * (w * t).cos();
                (
                    yaw,
                    pitch,
                    roll,
                    dx,
                    dy,
                    dz,
                    amp * w * (w * t).cos(),
                    amp * 0.45 * 2.0 * w * (2.0 * w * t).cos(),
                    -0.04 * w * (w * t).sin(),
                )
            }
            MotionPattern::HeadBob => {
                let w = 2.8;
                let pitch = (amp * 0.65) * (w * t).sin();
                let yaw = 0.08 * (0.5 * w * t).sin();
                let dy = 0.07 * (w * t).sin();
                let dz = -0.05 * (w * t).cos();
                (
                    yaw,
                    pitch,
                    0.0,
                    0.0,
                    dy,
                    dz,
                    0.08 * 0.5 * w * (0.5 * w * t).cos(),
                    amp * 0.65 * w * (w * t).cos(),
                    0.0,
                )
            }
            MotionPattern::FastYaw => {
                let w = 4.2;
                let yaw = (amp * 1.4) * (w * t).sin();
                (
                    yaw,
                    0.05 * (0.5 * w * t).cos(),
                    0.0,
                    0.04 * (w * t).sin(),
                    0.0,
                    0.0,
                    (amp * 1.4) * w * (w * t).cos(),
                    -0.05 * 0.5 * w * (0.5 * w * t).sin(),
                    0.0,
                )
            }
            MotionPattern::Orbit => {
                let w = 1.1;
                let r = 0.35;
                let dx = r * (w * t).cos();
                let dz = r * (w * t).sin();
                let yaw = -w * t * 0.25;
                (
                    yaw,
                    0.05 * (2.0 * w * t).sin(),
                    0.0,
                    dx,
                    0.02,
                    dz,
                    -0.25 * w,
                    0.1 * w * (2.0 * w * t).cos(),
                    0.0,
                )
            }
        };

        let yaw = yaw as f32 + self.yaw_offset_rad;
        let pitch = pitch as f32 + self.pitch_offset_rad;
        let roll = roll as f32;
        Pose {
            position: [dx as f32, 1.65 + dy as f32, dz as f32],
            orientation: quat_from_euler(yaw, pitch, roll),
            linear_velocity: match self.pattern {
                MotionPattern::Static => [0.0; 3],
                _ => [(dx * 0.8) as f32, (dy * 0.8) as f32, (dz * 0.8) as f32],
            },
            angular_velocity: [dpitch as f32, dyaw as f32, droll as f32],
        }
    }

    fn compute_controller(&self, id: ControllerId, idx: usize, t: f64) -> ControllerState {
        let sign = if idx == 0 { -1.0_f32 } else { 1.0_f32 };
        let phase = if idx == 0 {
            0.0
        } else {
            std::f64::consts::FRAC_PI_2
        };
        let swing = match self.pattern {
            MotionPattern::Static => 0.0_f32,
            _ => 0.12 * (1.6 * t + phase).sin() as f32,
        };
        let pose = Pose {
            position: [sign * 0.22 + swing * 0.25, 1.18 + swing * 0.5, -0.35],
            orientation: quat_from_euler(0.08 * sign + swing * 0.4, -0.25, 0.0),
            linear_velocity: [0.0; 3],
            angular_velocity: [0.0; 3],
        };

        let (pressed, touched, trigger, grip, thumbstick) = match self.input_pattern {
            InputPattern::Idle => (0u16, 0u16, 0.0_f32, 0.0_f32, [0.0_f32, 0.0]),
            InputPattern::TriggerPulse => {
                let trig = ((2.0 * t + phase).sin() * 0.5 + 0.5) as f32;
                let pressed = if trig > 0.65 {
                    if idx == 1 {
                        BTN_A_X
                    } else {
                        BTN_MENU
                    }
                } else {
                    0
                };
                (pressed, pressed, trig, 0.0, [0.0, 0.0])
            }
            InputPattern::ThumbstickScroll => {
                let sy = (1.5 * t + phase).sin() as f32 * 0.85;
                let sx = (0.75 * t).cos() as f32 * 0.35;
                let pressed = if sy.abs() > 0.7 && idx == 1 {
                    BTN_THUMBSTICK
                } else {
                    0
                };
                (
                    pressed,
                    BTN_THUMBSTICK,
                    if idx == 1 { 0.2 } else { 0.0 },
                    0.0,
                    [sx, sy],
                )
            }
            InputPattern::GripClick => {
                let active = ((1.2 * t + phase).sin()) > 0.0;
                let pressed = if active {
                    if idx == 1 {
                        BTN_B_Y
                    } else {
                        BTN_A_X
                    }
                } else {
                    0
                };
                (
                    pressed,
                    pressed,
                    0.0,
                    if active { 1.0 } else { 0.0 },
                    [0.0, 0.0],
                )
            }
            InputPattern::Combo => {
                let trig = ((2.5 * t + phase).sin() * 0.5 + 0.5) as f32;
                let grip = ((1.1 * t).cos() * 0.5 + 0.5) as f32;
                let sx = (1.3 * t).sin() as f32 * 0.7;
                let sy = (1.3 * t).cos() as f32 * 0.7;
                let mut pressed = 0u16;
                if trig > 0.7 {
                    pressed |= BTN_A_X;
                }
                if grip > 0.7 {
                    pressed |= BTN_B_Y;
                }
                (pressed, pressed | BTN_THUMBSTICK, trig, grip, [sx, sy])
            }
        };

        ControllerState {
            controller_id: id,
            tracked_pose: tracked_pose(pose),
            buttons: touch_plus_buttons::pack_wire_buttons(pressed, touched),
            trigger,
            grip,
            thumbstick,
        }
    }
}

fn tracked_pose(pose: Pose) -> TrackedPose {
    TrackedPose {
        pose,
        flags: PoseFlags::POSITION_VALID
            .union(PoseFlags::ORIENTATION_VALID)
            .union(PoseFlags::TRACKED)
            .union(PoseFlags::POSITION_TRACKED)
            .union(PoseFlags::ORIENTATION_TRACKED),
    }
}

/// Convert yaw/pitch/roll Euler angles (radians) into `[x, y, z, w]` unit quaternion.
pub fn quat_from_euler(yaw: f32, pitch: f32, roll: f32) -> [f32; 4] {
    let (sy, cy) = (yaw * 0.5).sin_cos();
    let (sp, cp) = (pitch * 0.5).sin_cos();
    let (sr, cr) = (roll * 0.5).sin_cos();

    let x = cy * sp * cr + sy * cp * sr;
    let y = sy * cp * cr - cy * sp * sr;
    let z = cy * cp * sr - sy * sp * cr;
    let w = cy * cp * cr + sy * sp * sr;

    let norm = (x * x + y * y + z * z + w * w).sqrt();
    if norm > 0.0 {
        [x / norm, y / norm, z / norm, w / norm]
    } else {
        [0.0, 0.0, 0.0, 1.0]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use snail_core::ClockDomain;

    #[test]
    fn unit_quaternions_and_monotone_sequences() {
        let mut gen = TrackingGenerator::new(MotionPattern::Figure8, InputPattern::Combo, 2);
        for step in 0..20_u64 {
            let obs = TimestampNs::new(ClockDomain::Headset, 1_000_000_000 + step * 11_111_111);
            let pred = TimestampNs::new(ClockDomain::Headset, obs.as_nanos() + 25_000_000);
            let target = TimestampNs::new(ClockDomain::Headset, pred.as_nanos() + 5_000_000);
            let sample = gen.next_sample(obs, pred, target, true);
            assert_eq!(sample.sequence.get(), (step + 1) as u32);
            assert_eq!(sample.reference_space_generation, Some(1));
            let q = sample.head.pose.orientation;
            let len = (q[0] * q[0] + q[1] * q[1] + q[2] * q[2] + q[3] * q[3]).sqrt();
            assert!((len - 1.0).abs() < 1e-5);
            assert!(sample.controllers[0].is_some());
            assert!(sample.controllers[1].is_some());
        }
        assert_eq!(gen.trigger_recenter(), 2);
        let sample = gen.next_sample(
            TimestampNs::new(ClockDomain::Headset, 2_000_000_000),
            TimestampNs::new(ClockDomain::Headset, 2_025_000_000),
            TimestampNs::new(ClockDomain::Headset, 2_030_000_000),
            true,
        );
        assert_eq!(sample.reference_space_generation, Some(2));
    }
}
