#![doc = include_str!("../README.md")]

pub mod codec;
pub mod decision;
pub mod estimate;
pub mod field;
pub mod geometry;
pub mod pacing;
pub mod plane;
pub mod testscene;
pub mod warp;

pub use codec::{
    budget_bytes_per_field, decode_payload, encode_payload, fit_to_budget, CodecError, Encoding,
    FittedField, MAX_FIELD_PAYLOAD, MAX_MOTION_CHUNKS, MOTION_CHUNK_BYTES,
};
pub use decision::{
    decide, extrapolation_ratio, Decision, FieldInfo, PresentedFrame, RefreshContext, SkipBucket,
    SkipReason, SswCounters,
};
pub use estimate::{
    estimate, finish, parallel_update, temporal_qpel, Estimate, EstimateError, EstimatorConfig,
    EyeInput, EyeRaw, Scan, UPDATES,
};
pub use field::{
    FieldError, FieldShape, MotionField, MAX_CONFIDENCE, MAX_GRID_DIM, MAX_MOTION_FIELD_DECODED,
};
pub use geometry::{prewarp_rotation, EyeIntrinsics, Quat};
pub use pacing::{LadderConfig, LadderStage, PacingController, PacingTarget, SswMode, WindowLoad};
pub use plane::{mean_abs_diff, psnr, Plane, PlaneError, PlaneRef};
pub use warp::{build_mesh, mesh_warp, MeshVertex};
