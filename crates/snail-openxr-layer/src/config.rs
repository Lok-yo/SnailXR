//! Explicit opt-in configuration for the synthetic host prototype.

use std::path::PathBuf;
use std::time::Duration;

use crate::injection::PosePolicy;

#[derive(Clone, Debug)]
pub(crate) struct WorkerConfig {
    pub socket: PathBuf,
    pub poll_interval: Duration,
    pub io_timeout: Duration,
    pub reconnect_interval: Duration,
    pub policy: PosePolicy,
}

impl WorkerConfig {
    /// Environment is read once on instance creation, never on a frame thread.
    pub fn from_env() -> Result<Option<Self>, String> {
        let Some(socket) = std::env::var_os("SNAILXR_POSE_SOCKET") else {
            return Ok(None);
        };
        if socket.is_empty() {
            return Err("SNAILXR_POSE_SOCKET is empty".into());
        }
        if std::env::var("SNAILXR_POSE_PROFILE").as_deref() != Ok("synthetic-v1") {
            return Err("SNAILXR_POSE_PROFILE=synthetic-v1 is required for this prototype".into());
        }
        let mut policy = PosePolicy::synthetic();
        policy.source_space_id = number("SNAILXR_POSE_SPACE_ID", 1, u64::MAX)?;
        policy.generation = number("SNAILXR_POSE_GENERATION", 1, u64::from(u32::MAX))? as u32;
        policy.clock_revision = number("SNAILXR_POSE_CLOCK_REVISION", 1, u64::MAX)?;
        policy.spatial_revision = number("SNAILXR_POSE_SPATIAL_REVISION", 1, u64::MAX)?;
        policy.max_sample_age_ns = millis("SNAILXR_POSE_MAX_AGE_MS", 50, 1000)?.as_nanos() as u64;
        policy.max_reply_age_ns = millis("SNAILXR_POSE_REPLY_TTL_MS", 50, 1000)?.as_nanos() as u64;
        policy.max_display_skew_ns =
            millis("SNAILXR_POSE_DISPLAY_SKEW_MS", 30, 1000)?.as_nanos() as u64;
        policy.max_uncertainty_ns =
            millis("SNAILXR_POSE_MAX_UNCERTAINTY_MS", 2, 100)?.as_nanos() as u64;
        Ok(Some(Self {
            socket: PathBuf::from(socket),
            poll_interval: millis("SNAILXR_POSE_POLL_MS", 2, 100)?,
            io_timeout: millis("SNAILXR_POSE_IO_TIMEOUT_MS", 25, 1000)?,
            reconnect_interval: millis("SNAILXR_POSE_RECONNECT_MS", 20, 1000)?,
            policy,
        }))
    }
}

fn number(name: &str, default: u64, maximum: u64) -> Result<u64, String> {
    match std::env::var(name) {
        Ok(value) => value
            .parse::<u64>()
            .ok()
            .filter(|value| *value > 0 && *value <= maximum)
            .ok_or_else(|| format!("{name} must be in 1..={maximum}")),
        Err(std::env::VarError::NotPresent) => Ok(default),
        Err(_) => Err(format!("{name} is not valid UTF-8")),
    }
}

fn millis(name: &str, default: u64, maximum: u64) -> Result<Duration, String> {
    number(name, default, maximum).map(Duration::from_millis)
}
