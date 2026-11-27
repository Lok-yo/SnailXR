#![doc = include_str!("../README.md")]

mod abr;
mod calibration_ipc;
mod calibration_observer;
pub mod control;
mod controller_guard;
mod desktop;
mod desktop_layer;
mod discovery;
mod fec_policy;
mod frame_host;
mod live_video;
mod metrics;
mod pose_fixture;
mod pose_input_ipc;
mod pose_ipc;
mod receiver;
mod runtime_bridge;
mod serve;
mod server;
mod socket_guard;
mod ssw_pacing;
mod ssw_record;
mod ssw_send;
pub mod streamers;
mod synthetic;

pub use abr::{AbrConfig, AbrController, AbrDecision};
pub use calibration_ipc::{
    CalibrationIpcService, CalibrationServiceReport, CalibrationTrackingReport,
    CalibrationTrackingSink,
};
pub use calibration_observer::{
    CalibrationCandidateSummary, CalibrationObservationReport, CalibrationObserver,
};
pub use desktop::{
    desktop_stream_size, DesktopLink, DesktopSource, DesktopVideoSettings, SourceListing,
    MAX_DESKTOP_STREAM,
};
pub use desktop_layer::{layer_stream_size, LayerFrame, LayerMailbox, LayerMailboxReport};
pub use discovery::{
    default_server_id_path, default_server_name, format_server_id, load_or_create_server_id,
    BeaconConfig, BeaconReport, BeaconService, FALLBACK_SERVER_NAME, MAX_PROBE_REPLIES_PER_SECOND,
};
pub use fec_policy::FecPolicy;
pub use frame_host::{
    DesktopHostConfig, DynamicStreamConfig, DynamicStreamController, FrameHostConfig,
    FrameHostReport, FrameIpcHostService, SswRecordAction,
};
pub use live_video::{LiveEncodedFrame, LiveMailboxReport, LiveVideoMailbox, LiveVideoReport};
pub use metrics::NsSummary;
pub use pose_fixture::{publish_pose_fixture, PoseFixtureReport, SYNTHETIC_HEAD_POSITION};
pub use pose_input_ipc::{PoseInputIpcService, PoseInputTrackingSink};
pub use pose_ipc::{
    IpcTrackingReport, IpcTrackingSink, PoseIpcService, PoseServiceReport, PoseSourceBinding,
};
pub use receiver::{
    LatestTracking, MappingReport, ReceiverConfig, ReceiverError, SessionReport, TrackingReceiver,
    M6_DIAGNOSTIC_SAMPLE_CAPACITY,
};
pub use runtime_bridge::{LiveTrackingSink, RuntimeBridgeReport, RuntimeTrackingBridge};
pub use serve::{
    clear_stale_socket, default_ipc_dir, lan_ipv4, prepare_private_dir, SERVE_CONTROL_PORT,
    SERVE_REALTIME_PORT,
};
pub use server::{
    format_bind_io_error, format_operator_error, BoundEndpoints, CompletedSessionReport, M6Server,
    ServerConfig, ServerError, ServerReport, SessionEndReason,
};
pub use snail_gpu::{
    luma_edge_contrast_score, supports_any_nvenc_codec, supports_vaapi_codec,
    supports_zero_copy_codec, I420Frame, I420Geometry, I420Resampler, ResampleQuality,
    SamplingStats, VaapiCodec,
};
pub use snail_telemetry::{DrsTelemetrySnapshot, E2eLatencySnapshot, LatencySummary};
pub use ssw_record::{
    halve_sbs_luma, SswRecordFrame, SswRecordPhase, SswRecordRequest, SswRecordStatus, SswRecorder,
    DEFAULT_SSW_RECORD_SECONDS, MAX_SSW_RECORD_SECONDS, SSW_RECORDING_MAGIC, SSW_RECORD_QUEUE,
};
pub use ssw_send::{
    build_field, LiveMotionField, SswChain, SswFrame, SswMode, SswSendStats, SswSkip,
    SSW_BUDGET_KBPS_DEFAULT, SSW_BUDGET_KBPS_MAX, SSW_BUDGET_KBPS_MIN, SSW_BUDGET_KBPS_STEP,
};
pub use synthetic::{
    synthetic_byte, M7SyntheticServer, SyntheticBoundEndpoints, SyntheticImpairment,
    SyntheticServerConfig, SyntheticServerReport, SyntheticSessionReport, VideoSourceProfile,
    M7_SYNTHETIC_DATAGRAM_BYTES, M7_SYNTHETIC_FRAME_BYTES,
};
