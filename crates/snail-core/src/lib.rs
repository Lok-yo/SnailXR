#![doc = include_str!("../README.md")]

mod config;
mod ids;
mod pose;
mod time;
mod tracking;

pub use config::{Capabilities, ConfigurationError, StreamConfiguration};
pub use ids::{ControllerId, FrameId, SessionId};
pub use pose::Pose;
pub use time::{ClockDomain, DurationNs, TimeArithmeticError, TimestampNs};
pub use tracking::{
    touch_plus_buttons, ControllerInputSnapshot, ControllerPoseSample, HapticPulse,
    PoseComponentState, PoseSample, PoseValidity, ReferenceSpaceGeneration, TrackingSnapshot,
};
