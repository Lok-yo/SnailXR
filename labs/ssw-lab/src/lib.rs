#![doc = include_str!("../README.md")]

pub mod metrics;
pub mod recording;
pub mod run;
pub mod scenes;
pub mod sequence;

pub use recording::{Recording, RecordingWriter};
pub use run::{run_sequence, summarize, Cadence, FrameResult, LabConfig, Outcome, Score, Summary};
pub use scenes::{catalog, SceneSpec, SyntheticSequence};
pub use sequence::{FrameMeta, LabError, Sequence};
