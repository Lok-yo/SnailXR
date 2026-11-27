#![doc = include_str!("../README.md")]
#![deny(unsafe_code)]

#[cfg(not(target_os = "linux"))]
compile_error!("snail-local-ipc currently supports Linux hosts only");

pub mod calibration;
pub mod capture_ipc;
#[allow(unsafe_code)]
mod clock;
#[allow(unsafe_code)]
mod connect;
mod model;
mod slot;
#[allow(unsafe_code)]
mod uinput_keyboard;
#[allow(unsafe_code)]
mod uinput_pointer;
mod unix;
mod wire;

pub mod frame_ipc;
pub mod input;
pub mod mirror;

pub use capture_ipc::{
    capture_pair, default_capture_socket, BufferInfo, BufferKind, CaptureClient, CaptureConn,
    CaptureEvent, CaptureFrame, CaptureListener, CaptureRequest, CaptureStatus, OutputInfo,
    CAPTURE_IPC_VERSION, CAPTURE_MSG_LEN, CAPTURE_SOCKET_NAME, FRAME_FLAG_CONTENT_CHANGED,
    FRAME_FLAG_CURSOR_CHANGED, MAX_CAPTURE_OUTPUTS, MAX_OUTPUT_NAME_BYTES,
};
pub use clock::{local_date_time, LocalDateTime, SystemMonotonicClock};
pub use frame_ipc::{
    create_raw_rgba_memfd, seqpacket_pair, CompositorVisualsMsg, FrameClientMessage,
    FrameIpcClient, FrameIpcListener, FrameIpcServerConn, ImageTable, OverlayLayerMsg,
    RegisterImageMsg, ServerFrameFeedbackMsg, SubmitEyeMsg, UnregisterImageMsg, UploadRawImageMsg,
    FRAME_CLIENT_MSG_LEN, FRAME_IPC_VERSION, FRAME_SERVER_MSG_LEN, MAX_COMPOSITOR_OVERLAY_SLOTS,
    MAX_RAW_UPLOAD_BYTES, MAX_RAW_UPLOAD_DIM, MAX_REGISTERED_IMAGES,
    OVERLAY_TRANSFORM_ABSOLUTE_SEATED, OVERLAY_TRANSFORM_ABSOLUTE_STANDING,
    OVERLAY_TRANSFORM_HEAD_RELATIVE, OVERLAY_TRANSFORM_LEFT_CONTROLLER,
    OVERLAY_TRANSFORM_RIGHT_CONTROLLER,
};
pub use input::{
    bind_v2_listener, serve_v2_connection_until, touch_plus_buttons, HapticPulseCmd,
    LatestPoseInputSlot, PoseV2Client, PoseV2Reply, TouchPlusControllerState, MAX_HAPTIC_COMMANDS,
    PROTOCOL_VERSION_V2, REQUEST_V2_LEN, RESPONSE_V2_LEN,
};
pub use model::{InvalidationReason, PoseSource, PoseUpdate};
pub use slot::{LatestPoseSlot, PublishResult, SlotError, SlotSnapshot, SlotStats};
pub use uinput_keyboard::VirtualKeyboard;
pub use uinput_pointer::VirtualPointer;
pub use unix::{serve_connection, serve_connection_until, PoseIpcListener, PoseIpcReport};
pub use wire::{PoseClient, PoseCursor, PoseReply, PoseReplyState, ServerEpoch};

/// Fixed request size for the local pose protocol v1.
pub const REQUEST_LEN: usize = 60;
/// Fixed response size for the local pose protocol v1.
pub const RESPONSE_LEN: usize = 192;
/// Local pose protocol version.
pub const PROTOCOL_VERSION: u16 = 1;
