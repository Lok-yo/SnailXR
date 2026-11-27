//! Full-rate frame sequences the lab drops frames from: synthetic scenes
//! (`scenes`) or recordings of real games (`recording`, written by
//! `snail-server --ssw-record`, PR-4).

use std::fmt;
use std::path::PathBuf;

use snail_ssw::{EyeIntrinsics, Plane, Quat};

/// Per-frame metadata, mirroring the fields of `FrameMetadata` the SSW
/// pipeline needs.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FrameMeta {
    /// Frame identity, strictly increasing.
    pub frame_id: u64,
    /// `render_pose_time` in nanoseconds (any epoch), strictly increasing.
    pub render_ns: u64,
    /// Configuration revision; a change resets estimation.
    pub config_revision: u32,
    /// Reference-space generation; a change (recenter) resets estimation.
    pub reference_space_generation: u32,
    /// Head position in metres (unused until PR-10).
    pub position: [f32; 3],
    /// Head orientation of the render pose (view → tracking space).
    pub orientation: Quat,
}

/// A sequence of full-rate frames with known poses.
pub trait Sequence {
    /// Display name.
    fn name(&self) -> &str;
    /// Encoded pixels per stored pixel (1, or 2 for the ½-res luma).
    fn plane_scale(&self) -> u8;
    /// Projection of each eye at the **stored** resolution. All eyes have the
    /// same size.
    fn eyes(&self) -> &[EyeIntrinsics];
    /// Metadata of every frame.
    fn frames(&self) -> &[FrameMeta];
    /// Luma of every eye of frame `index`.
    fn load(&self, index: usize) -> Result<Vec<Plane>, LabError>;
}

/// Lab failure.
#[derive(Debug)]
pub enum LabError {
    /// File-system error on a path.
    Io(PathBuf, std::io::Error),
    /// Malformed recording or image.
    Format(String),
    /// Invalid command line or configuration.
    Usage(String),
}

impl fmt::Display for LabError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(path, error) => write!(f, "{}: {error}", path.display()),
            Self::Format(message) => write!(f, "invalid recording: {message}"),
            Self::Usage(message) => write!(f, "{message}"),
        }
    }
}

impl std::error::Error for LabError {}
