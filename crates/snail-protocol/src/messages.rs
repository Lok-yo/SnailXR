//! SnailXR M2 message contracts.

use snail_core::{FrameId, SessionId, TimestampNs};

use crate::audio::{AudioCodecId, AudioDirection};
use crate::desktop::{PointerButtonId, Source, StreamContent};
use crate::list::WireList;
use crate::settings::{SettingDescriptor, SettingEntry, SettingResult};
use crate::ssw::{motion_field_decoded_len, MotionFieldEncoding, MotionFieldFlags};
use crate::types::{
    CodecId, ControllerState, DisconnectReason, EndpointCapabilities, FrameFlags, FrameMetadata,
    KeyframeReason, ProtocolVersion, Sequence, StreamId, StreamProtocolConfiguration,
    StreamStopReason, TrackedPose,
};

/// First handshake message, sent before a session ID has been assigned.
///
/// `sequence` is the first reliable-control sequence chosen by the client.
/// This message has no timestamp because ordering and retry are control-channel
/// concerns. A malformed or incompatible hello rejects the handshake.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ClientHello<'a> {
    /// Reliable-control sequence number.
    pub sequence: Sequence,
    /// Version the client proposes. It must equal the envelope version.
    pub version: ProtocolVersion,
    /// UTF-8 diagnostic name, limited to [`crate::MAX_CLIENT_NAME_BYTES`].
    pub client_name: &'a str,
    /// Transport- and runtime-neutral endpoint capabilities.
    pub capabilities: EndpointCapabilities,
}

/// Handshake acceptance and session assignment from the server.
///
/// Duplicate messages with the same control sequence and session ID are
/// idempotent. A client must discard any prior session state before accepting a
/// different nonzero session ID.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ServerHello {
    /// Reliable-control sequence number.
    pub sequence: Sequence,
    /// Version selected for this session.
    pub accepted_version: ProtocolVersion,
    /// Full session identity, also present in the common envelope.
    pub session_id: SessionId,
    /// Capabilities offered by the server.
    pub capabilities: EndpointCapabilities,
}

/// Liveness sample for an established session.
///
/// Sequence numbers belong to the heartbeat stream. `local_time` is monotonic
/// in the sender's clock and is not directly comparable to the peer's clock.
/// Missing heartbeats contribute to a configurable timeout; they are not
/// retransmitted as stale samples.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Heartbeat {
    /// Heartbeat stream sequence.
    pub sequence: Sequence,
    /// Sender-local monotonic send time.
    pub local_time: TimestampNs,
}

/// First half of a four-timestamp clock synchronization exchange.
///
/// `t1` is captured by the headset at the documented transport-send boundary.
/// A request may be dropped; a later sequence supersedes it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ClockSyncRequest {
    /// Synchronization exchange sequence.
    pub sequence: Sequence,
    /// Headset-local request send time.
    pub t1: TimestampNs,
}

/// Server timestamps for a clock synchronization request.
///
/// The response echoes `sequence` and `t1`; `t2` and `t3` use the PC clock.
/// The headset records `t4` locally on receipt. Invalid domains or `t3 < t2`
/// reject the sample. Lost responses are not retransmitted after a newer probe.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ClockSyncResponse {
    /// Synchronization exchange sequence.
    pub sequence: Sequence,
    /// Echoed headset request send time.
    pub t1: TimestampNs,
    /// PC-local receive time.
    pub t2: TimestampNs,
    /// PC-local response send time.
    pub t3: TimestampNs,
}

/// Completes a four-timestamp exchange for consumers on the PC.
///
/// The headset records `t4` at the transport-receive boundary and publishes the
/// complete immutable sample. Both endpoints can then run the same estimator.
/// This timing-stream message is replaceable: loss is recovered by a later
/// sequence rather than retransmitting a stale sample. Introduced in v0.2.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ClockSyncComplete {
    /// Sequence shared by the three messages in this exchange.
    pub sequence: Sequence,
    /// Headset-local request send time.
    pub t1: TimestampNs,
    /// PC-local request receive time.
    pub t2: TimestampNs,
    /// PC-local response send time.
    pub t3: TimestampNs,
    /// Headset-local response receive time.
    pub t4: TimestampNs,
}

/// Latest-state tracking snapshot from the headset.
///
/// Tracking sequences form their own unreliable stream. Receivers process a
/// packet only when it is newer than the last accepted sequence. All times use
/// the headset clock: `observed_time` is the local acquisition boundary,
/// `pose_time` is when the returned poses are valid, and
/// `target_display_time` is the intended display target. Missing packets are
/// not retransmitted; the newest valid snapshot replaces older state.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TrackingPacket {
    /// Tracking stream sequence.
    pub sequence: Sequence,
    /// Time the headset obtained this snapshot.
    pub observed_time: TimestampNs,
    /// Evaluation time represented by the included poses.
    pub pose_time: TimestampNs,
    /// Headset display time for which tracking was requested.
    pub target_display_time: TimestampNs,
    /// Nonzero generation of the shared reference-space interpretation.
    ///
    /// This is `None` only when a v0.1-v0.3 packet is decoded. Encoding v0.4
    /// requires `Some(nonzero)`; older envelope versions require `None` so the
    /// encoder cannot silently discard spatial provenance.
    pub reference_space_generation: Option<u32>,
    /// Head pose.
    pub head: TrackedPose,
    /// Up to two primary controller snapshots without heap allocation.
    pub controllers: [Option<ControllerState>; 2],
}

/// Graceful or diagnostic end of an established session.
///
/// This reliable-control message is idempotent. Receipt closes the matching
/// session generation and releases its in-flight data; stale-session messages
/// remain invalid.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Disconnect {
    /// Reliable-control sequence number.
    pub sequence: Sequence,
    /// Reason supplied to the peer.
    pub reason: DisconnectReason,
}

/// Reliable request to create one stream generation.
///
/// The receiver validates the configuration against negotiated capabilities
/// and answers with [`StreamReady`]. Duplicate control sequences are
/// idempotent. Video must not begin until the matching revision is ready.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct StreamStart {
    /// Reliable-control sequence number.
    pub sequence: Sequence,
    /// Fresh nonzero ID, never reused within the session.
    pub stream_id: StreamId,
    /// Nonzero configuration revision.
    pub config_revision: u32,
    /// First frame ID that may use this stream.
    pub initial_frame_id: FrameId,
    /// Negotiated stream configuration.
    pub configuration: StreamProtocolConfiguration,
    /// What the stream shows. Sent from v0.7; older sessions decode it as
    /// [`StreamContent::Immersive`] and cannot encode anything else.
    pub content: StreamContent,
}

/// Reliable acknowledgement that a stream configuration is ready.
///
/// A sender may begin video only after this message matches both the stream ID
/// and revision. Duplicate acknowledgements are harmless.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct StreamReady {
    /// Reliable-control sequence number.
    pub sequence: Sequence,
    /// Stream generation being acknowledged.
    pub stream_id: StreamId,
    /// Configuration revision ready for decoding.
    pub config_revision: u32,
}

/// One independently validated fragment of an encoded frame.
///
/// Video sequences form an unreliable stream and detect loss/reordering; they
/// do not request automatic retransmission. `fragment_offset` and
/// `encoded_frame_len` permit deterministic placement into bounded assembly
/// storage. Metadata is repeated in every fragment so identity, revision, and
/// deadline remain available when fragment zero is lost. `payload` borrows the
/// receive buffer on decode, enabling a future bounded zero-copy handoff.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct VideoPacket<'a> {
    /// Video packet sequence.
    pub sequence: Sequence,
    /// Stream generation that owns the frame.
    pub stream_id: StreamId,
    /// Frame identity, timing, rendering provenance, and dependency flags.
    pub metadata: FrameMetadata,
    /// Zero-based fragment index.
    pub packet_index: u16,
    /// Total fragment count, bounded by the wire contract.
    pub packet_count: u16,
    /// Byte offset in the complete encoded frame.
    pub fragment_offset: u32,
    /// Total encoded frame size in bytes.
    pub encoded_frame_len: u32,
    /// Borrowed encoded bytes, limited to [`crate::MAX_VIDEO_DATA_BYTES`].
    pub payload: &'a [u8],
}

/// Compact `v0.5` source or XOR-parity shard for one encoded video frame.
///
/// Full [`FrameMetadata`] (`97` bytes) is serialized once at the front of the
/// logical source buffer `[FrameMetadata || encoded_frame_bytes]`, removing the
/// repeated pose/timestamp overhead from every fragment while allowing XOR
/// parity shards to reconstruct lost metadata as well as encoded video.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct VideoShardPacket<'a> {
    /// Video packet sequence.
    pub sequence: Sequence,
    /// Stream generation that owns the frame.
    pub stream_id: StreamId,
    /// Frame identity.
    pub frame_id: FrameId,
    /// Nonzero configuration revision that encoded this frame.
    pub config_revision: u32,
    /// Requested display time in [`snail_core::ClockDomain::Headset`].
    pub target_display_time: TimestampNs,
    /// Frame dependency/discontinuity flags.
    pub flags: FrameFlags,
    /// Total byte length of `[FrameMetadata (97 B) || encoded_frame_bytes]`.
    pub payload_total_len: u32,
    /// Uniform shard stride in bytes (`1..=crate::MAX_VIDEO_SHARD_BYTES`).
    pub shard_bytes: u16,
    /// Source shard count (`K >= 1`).
    pub data_shards: u16,
    /// XOR FEC parity shard count (`M >= 0`).
    pub parity_shards: u16,
    /// Maximum data shards protected per interleaved parity group (`0` iff `parity_shards == 0`).
    pub group_size: u8,
    /// Zero-based shard index (`0..K` = data, `K..K+M` = XOR parity).
    pub shard_index: u16,
    /// Borrowed shard payload bytes (`1..=shard_bytes`).
    pub payload: &'a [u8],
}

impl VideoShardPacket<'_> {
    /// Returns whether this shard carries systematic XOR parity instead of source data.
    pub const fn is_parity(&self) -> bool {
        self.shard_index >= self.data_shards
    }
}

/// Coalescible request for an independently decodable frame.
///
/// Reliable-control sequences make duplicates detectable. A sender should
/// coalesce repeated requests and resume at a suitable keyframe; this protocol
/// message does not mandate retransmitting expired video.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct KeyframeRequest {
    /// Reliable-control sequence number.
    pub sequence: Sequence,
    /// Stream generation needing recovery.
    pub stream_id: StreamId,
    /// Recovery trigger.
    pub reason: KeyframeReason,
    /// Last frame known to have decoded correctly.
    pub last_good_frame: FrameId,
}

/// Replaceable cumulative observation of one unreliable video stream.
///
/// Feedback is transport-neutral and does not request retransmission. A newer
/// `sequence` completely supersedes an older snapshot for the same stream.
/// Counters are cumulative from the beginning of the stream generation so a
/// dropped feedback datagram does not create a telemetry hole. `packet_shortfall`
/// is the current derived deficit and may decrease if reordered packets arrive.
/// Policy layers may derive windows from successive accepted snapshots.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct VideoFeedback {
    /// Feedback-stream sequence number.
    pub sequence: Sequence,
    /// Video stream generation described by this snapshot.
    pub stream_id: StreamId,
    /// Headset-local time at which the snapshot was produced.
    pub observed_time: TimestampNs,
    /// Video packet positions expected through the highest observed sequence.
    pub expected_packets: u64,
    /// Valid video datagrams observed, including classified duplicates.
    pub received_packets: u64,
    /// Receiver-computed packet deficit after accounting for known duplicates.
    pub packet_shortfall: u64,
    /// Packet duplicates classified by the receiver.
    pub duplicate_packets: u32,
    /// Older packet sequences classified by the receiver.
    pub reordered_packets: u32,
    /// Frames assembled completely.
    pub completed_frames: u64,
    /// Incomplete, expired, or capacity-evicted frames.
    pub dropped_frames: u64,
    /// Largest forward video-sequence gap observed before reordering is resolved.
    pub maximum_sequence_gap: u32,
}

impl VideoFeedback {
    /// Cumulative deficit as parts per million of expected packet positions.
    pub fn packet_shortfall_ppm(self) -> u32 {
        if self.expected_packets == 0 {
            return 0;
        }
        let scaled = u128::from(self.packet_shortfall) * 1_000_000;
        u32::try_from(scaled / u128::from(self.expected_packets)).unwrap_or(u32::MAX)
    }
}

/// Best-effort controller haptic vibration pulse sent from PC server to headset.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct HapticFeedback {
    /// Channel sequence number.
    pub sequence: Sequence,
    /// Target controller identity (`LEFT` or `RIGHT`).
    pub controller_id: snail_core::ControllerId,
    /// Pulse duration in nanoseconds (`0` for shortest hardware pulse).
    pub duration_ns: u64,
    /// Target vibration frequency in Hz (`0.0` for runtime default).
    pub frequency_hz: f32,
    /// Normalized vibration amplitude in `0.0..=1.0`.
    pub amplitude: f32,
}

/// Reliable request to stop one stream while preserving the session.
///
/// The command is idempotent. The receiver discards incomplete data for this
/// stream ID and must not reinterpret delayed packets as a later stream.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct StreamStop {
    /// Reliable-control sequence number.
    pub sequence: Sequence,
    /// Stream generation to stop.
    pub stream_id: StreamId,
    /// Stop reason.
    pub reason: StreamStopReason,
}

/// Quantile summary for one telemetry stage in nanoseconds.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct TelemetryQuantiles {
    /// Total observations recorded during this stream generation.
    pub total_observations: u64,
    /// Number of recent samples retained for percentile computation.
    pub retained_observations: u16,
    /// Minimum retained duration in nanoseconds.
    pub minimum_ns: i64,
    /// Median retained duration in nanoseconds.
    pub p50_ns: i64,
    /// 95th percentile retained duration in nanoseconds.
    pub p95_ns: i64,
    /// Maximum retained duration in nanoseconds.
    pub maximum_ns: i64,
}

/// Replaceable periodic headset-to-PC stage latency summary (`v0.5`).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ClientTelemetry {
    /// Telemetry-stream sequence number.
    pub sequence: Sequence,
    /// Video stream generation described by this telemetry snapshot.
    pub stream_id: StreamId,
    /// Headset-local time at which the snapshot was produced.
    pub observed_time: TimestampNs,
    /// Best accepted clock-sync RTT in nanoseconds (`0` when unknown).
    pub rtt_ns: u64,
    /// Conservative clock mapping uncertainty in nanoseconds (`0` when unknown).
    pub clock_uncertainty_ns: u64,
    /// Frames dropped at headset presentation due to missed target display time.
    pub presentation_late_drops: u64,
    /// Fragment reassembly duration (`first fragment` -> `complete frame`).
    pub reassembly: TelemetryQuantiles,
    /// Hardware decoder admission-to-output duration.
    pub decode: TelemetryQuantiles,
    /// Vulkan AHB-to-swapchain conversion duration.
    pub ahb_convert: TelemetryQuantiles,
    /// Headset `present_now - render_pose_time`.
    pub pose_age_at_present: TelemetryQuantiles,
    /// Headset `present_now - mapped(source_time)`.
    pub source_mapped_to_present: TelemetryQuantiles,
    /// Headset `assembled_at - mapped(source_time)`.
    pub lan_source_to_receive: TelemetryQuantiles,
}

/// Request for the peer's current settings (`v0.7`, `SETTINGS_V1`).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SettingsQuery {
    /// Reliable-control sequence number.
    pub sequence: Sequence,
}

/// Every setting the server exposes, with ranges (`v0.7`, `SETTINGS_V1`).
///
/// Sent in reply to [`SettingsQuery`] and again, unrequested, whenever
/// `revision` changes for any reason (for example a change typed on the PC).
/// The newest revision replaces older snapshots. IDs are unique.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SettingsSnapshot<'a> {
    /// Reliable-control sequence number.
    pub sequence: Sequence,
    /// Settings revision; it changes after every applied batch.
    pub revision: u32,
    /// Up to [`crate::MAX_SNAPSHOT_SETTINGS`] settings.
    pub settings: WireList<'a, SettingDescriptor>,
}

/// Requested changes applied as one batch (`v0.7`, `SETTINGS_V1`).
///
/// If `base_revision` is not the current revision nothing is applied and every
/// entry is answered with `Stale`. IDs are unique.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SettingsUpdate<'a> {
    /// Reliable-control sequence number.
    pub sequence: Sequence,
    /// Revision of the snapshot the changes were based on.
    pub base_revision: u32,
    /// `1..=`[`crate::MAX_UPDATE_SETTINGS`] changes.
    pub changes: WireList<'a, SettingEntry>,
}

/// Outcome of one [`SettingsUpdate`] (`v0.7`, `SETTINGS_V1`).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SettingsResult<'a> {
    /// Reliable-control sequence number.
    pub sequence: Sequence,
    /// `sequence` of the update being answered.
    pub update_sequence: Sequence,
    /// Settings revision after the batch.
    pub revision: u32,
    /// One result per update entry, in the same order.
    pub results: WireList<'a, SettingResult>,
}

/// Desktop sources the server can show (`v0.7`, `DESKTOP_V1`).
///
/// Sent when the list changes and after [`SourceSelect`]. IDs are unique.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SourceList<'a> {
    /// Reliable-control sequence number.
    pub sequence: Sequence,
    /// Up to [`crate::MAX_SOURCES`] sources.
    pub sources: WireList<'a, Source<'a>>,
}

/// Request to show another desktop source (`v0.7`, `DESKTOP_V1`).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SourceSelect {
    /// Reliable-control sequence number.
    pub sequence: Sequence,
    /// Nonzero [`Source::id`].
    pub source_id: u32,
}

/// Latest pointer position over the active source (`v0.7`, `POINTER_V1`).
///
/// Unreliable: a newer `sequence` replaces older positions and lost ones are
/// not resent.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PointerMotion {
    /// Pointer stream sequence.
    pub sequence: Sequence,
    /// Source the coordinates refer to.
    pub source_id: u32,
    /// Horizontal position in `0.0..=1.0`, left to right.
    pub u: f32,
    /// Vertical position in `0.0..=1.0`, top to bottom.
    pub v: f32,
}

/// Pointer button press or release (`v0.7`, `POINTER_V1`).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PointerButton {
    /// Reliable-control sequence number.
    pub sequence: Sequence,
    /// Button.
    pub button: PointerButtonId,
    /// `true` when pressed, `false` when released.
    pub pressed: bool,
}

/// Scroll by wheel notches; fractions allowed (`v0.7`, `POINTER_V1`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PointerScroll {
    /// Reliable-control sequence number.
    pub sequence: Sequence,
    /// Horizontal notches, positive to the right.
    pub dx: f32,
    /// Vertical notches, positive down.
    pub dy: f32,
}

/// Server challenge that starts authentication (`v0.7`, `PAIRING_V1`).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PairingChallenge {
    /// Reliable-control sequence number.
    pub sequence: Sequence,
    /// Fresh random bytes for this session.
    pub nonce: [u8; 16],
    /// Stable server identity, used by the headset to pick its secret.
    pub server_id: [u8; 16],
}

/// Headset answer to [`PairingChallenge`] (`v0.7`, `PAIRING_V1`).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PairingResponse {
    /// Reliable-control sequence number.
    pub sequence: Sequence,
    /// Stable headset identity, used by the server to pick its secret.
    pub client_id: [u8; 16],
    /// Message authentication code over the challenge.
    pub mac: [u8; 32],
}

/// One self-describing chunk of a frame's motion field (`v0.8`, `SSW_V1`).
///
/// Unreliable P→Q datagram (RFC-0007 §2.1). A field is split into
/// `chunk_count` chunks that can be assembled in any order. Every chunk except
/// the last carries exactly [`crate::MOTION_CHUNK_BYTES`]; the last carries the
/// rest of `payload_total`. All header fields except `chunk_index` must match
/// between the chunks of one `frame_id` ([`Self::same_field_as`]); otherwise the
/// receiver drops the whole field. Losing a field never affects video.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MotionFieldChunk<'a> {
    /// `FrameId` of the video frame N this field accompanies.
    pub frame_id: FrameId,
    /// Previously sent frame the motion is measured from (`< frame_id`).
    pub prev_frame_id: FrameId,
    /// Nonzero configuration revision, equal to N's `FrameMetadata`.
    pub config_revision: u32,
    /// `render_pose_time(N) - render_pose_time(prev)` in headset nanoseconds,
    /// `1 ms..=100 ms`.
    pub source_interval_ns: u32,
    /// Views in the field; `2` (side by side) in v0.8.
    pub eyes: u8,
    /// Blocks per eye horizontally (`1..=160`).
    pub grid_w: u8,
    /// Blocks per eye vertically (`1..=160`).
    pub grid_h: u8,
    /// Block edge in encoded pixels: `8`, `16` or `32`.
    pub block_px: u8,
    /// Vector subdivisions per pixel: `1`, `2` or `4`.
    pub quant: u8,
    /// Processing flags; `HEAD_COMPENSATED` is mandatory.
    pub flags: MotionFieldFlags,
    /// Payload compression.
    pub encoding: MotionFieldEncoding,
    /// Zero-based chunk index (`< chunk_count`).
    pub chunk_index: u8,
    /// Chunks of this field, `ceil(payload_total / MOTION_CHUNK_BYTES)`, `1..=48`.
    pub chunk_count: u8,
    /// Compressed bytes of the whole field across all chunks (`>= 1`).
    pub payload_total: u16,
    /// Borrowed bytes of this chunk.
    pub payload: &'a [u8],
}

impl MotionFieldChunk<'_> {
    /// Exact decompressed size of the whole field, `2B + ceil(B / 4)` with
    /// `B = eyes * grid_w * grid_h`.
    pub const fn decoded_len(&self) -> usize {
        motion_field_decoded_len(self.eyes, self.grid_w, self.grid_h)
    }

    /// Byte offset of this chunk inside the compressed field.
    pub const fn payload_offset(&self) -> usize {
        self.chunk_index as usize * crate::wire::MOTION_CHUNK_BYTES
    }

    /// Whether both chunks carry the same 36-byte header apart from
    /// `chunk_index`, i.e. may belong to the same field.
    pub fn same_field_as(&self, other: &MotionFieldChunk<'_>) -> bool {
        self.frame_id == other.frame_id
            && self.prev_frame_id == other.prev_frame_id
            && self.config_revision == other.config_revision
            && self.source_interval_ns == other.source_interval_ns
            && self.eyes == other.eyes
            && self.grid_w == other.grid_w
            && self.grid_h == other.grid_h
            && self.block_px == other.block_px
            && self.quant == other.quant
            && self.flags == other.flags
            && self.encoding == other.encoding
            && self.chunk_count == other.chunk_count
            && self.payload_total == other.payload_total
    }
}

/// Cumulative synchronous spacewarp counters of the headset (`v0.8`, `SSW_V1`).
///
/// Unreliable Q→P datagram sent at 1 Hz (RFC-0007 §2.2). Counters saturate;
/// a newer snapshot replaces older ones.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct SswTelemetry {
    /// Refreshes presented with a synthesized frame.
    pub synth_frames: u32,
    /// Refreshes presented with a new real frame.
    pub real_frames: u32,
    /// Skips: no complete field for the last presented frame.
    pub skip_no_field: u32,
    /// Skips: `SCENE_CUT`, keyframe or configuration change.
    pub skip_scene_cut: u32,
    /// Skips: stale configuration revision or reference-space generation.
    pub skip_revision: u32,
    /// Skips: extrapolation ratio `r` outside `(0, 1]`.
    pub skip_ratio: u32,
    /// Skips: the field's `prev_frame_id` was not the previously presented frame.
    pub skip_prev_mismatch: u32,
    /// Fields that arrived after they were needed.
    pub late_field: u32,
    /// Chunks rejected (malformed, mismatched header or duplicate).
    pub chunks_rejected: u32,
    /// Median warp GPU time in microseconds.
    pub warp_gpu_us_p50: u32,
    /// 95th percentile warp GPU time in microseconds.
    pub warp_gpu_us_p95: u32,
    /// Median time a field arrived before it was needed, in microseconds;
    /// negative when late.
    pub field_lead_us_p50: i32,
}

/// One self-describing bidirectional audio frame (`v0.9`, `AUDIO_V1` / `MIC_V1`).
///
/// Unreliable UDP datagram (RFC-0008 §2.3). Downlink frames (`direction = Downlink`)
/// carry stereo PCM captured from the Linux virtual speaker sink `snailXR (Audio)`.
/// Uplink frames (`direction = UplinkMic`) carry mono or stereo PCM captured from
/// the headset microphone and routed into the Linux virtual source `snailXR (Microphone)`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AudioPacket<'a> {
    /// Monotonic sequence number scoped to `(stream_id, direction)`.
    pub sequence: Sequence,
    /// Active stream generation that owns this audio stream.
    pub stream_id: StreamId,
    /// Transfer direction (`Downlink` = PC → Quest, `UplinkMic` = Quest → PC).
    pub direction: AudioDirection,
    /// Audio payload encoding (`PcmS16Le` in v0.9).
    pub codec: AudioCodecId,
    /// Interleaved channel count (`1` = mono, `2` = stereo).
    pub channels: u8,
    /// Sample rate in Hz (`48_000` in v0.9).
    pub sample_rate_hz: u16,
    /// Samples per channel in this packet (`48..=340`, default `240` = 5 ms).
    pub frame_samples: u16,
    /// Borrowed interleaved little-endian `i16` PCM bytes.
    pub payload: &'a [u8],
}

/// In-VR desktop overlay state sent from headset to server (`v0.9`, `DESKTOP_OVERLAY_V1`).
///
/// Carried on TCP for reliable open/close edges and on UDP for smooth
/// controller-grabbed repositioning while visible.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DesktopOverlay {
    /// Monotonic overlay update sequence shared across TCP and UDP.
    pub sequence: Sequence,
    /// Nonzero [`Source::id`] to show, or `0` to follow the server's active monitor.
    pub source_id: u32,
    /// Whether the desktop quad should be composited over the VR scene.
    pub visible: bool,
    /// Quad centre in headset LOCAL space (metres).
    pub position: [f32; 3],
    /// Unit orientation quaternion `[x, y, z, w]` in headset LOCAL space (+Z faces viewer).
    pub orientation: [f32; 4],
    /// Quad width and height in metres.
    pub size: [f32; 2],
}

/// One native desktop layer stream (`v0.10`, `DESKTOP_LAYER_V1`).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DesktopLayerConfig {
    /// Stream of the layer frames; never the active main stream.
    pub stream_id: StreamId,
    /// Nonzero configuration revision; a new one restarts the layer decoder.
    pub config_revision: u32,
    /// First frame ID of this configuration.
    pub initial_frame_id: FrameId,
    /// Codec of the layer frames.
    pub codec: CodecId,
    /// Encoded width in pixels: even, `64..=4096`.
    pub width: u16,
    /// Encoded height in pixels: even, `64..=4096`.
    pub height: u16,
    /// Captured monitor ([`crate::Source::id`]), nonzero.
    pub source_id: u32,
}

/// Starts, reconfigures or stops the native desktop layer stream (`v0.10`,
/// `DESKTOP_LAYER_V1`, server to headset, reliable).
///
/// While a layer stream runs, the server sends the in-VR desktop as
/// `VideoShard` frames of `stream_id` and no longer composites it into the
/// eyes; the headset shows them on its own composition layer.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DesktopLayerStream {
    /// Control sequence.
    pub sequence: Sequence,
    /// The running layer stream, or `None` when there is none.
    pub stream: Option<DesktopLayerConfig>,
}

/// Virtual keyboard key press or release sent from headset to server
/// (`v0.11`, `KEYBOARD_V1`, RFC-0009).
///
/// Carried exclusively on the reliable TCP control stream so press/release
/// pairs are never lost or reordered. Modifiers are ordinary key events
/// (`KEY_LEFTSHIFT` down, `KEY_A` down/up, `KEY_LEFTSHIFT` up).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct KeyEvent {
    /// Reliable-control sequence number.
    pub sequence: Sequence,
    /// Linux evdev `KEY_*` code (`1..=crate::MAX_KEY_CODE`).
    pub key: u16,
    /// `true` when pressed, `false` when released.
    pub pressed: bool,
}

/// Headset request to the clip replay buffer (`v0.12`, `STREAMERS_V1`,
/// RFC-0010). Reliable control stream only.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ClipCommand {
    /// Request sequence, echoed by the answering [`StreamersStatus`].
    pub sequence: Sequence,
    /// What to do.
    pub action: crate::ClipAction,
}

/// State of the server's «Streamers» features (`v0.12`, `STREAMERS_V1`,
/// RFC-0010): sent unsolicited at most twice a second while it changes, and
/// as the answer to every [`ClipCommand`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct StreamersStatus {
    /// Sequence of the answered [`ClipCommand`], `0` when unsolicited.
    pub sequence: Sequence,
    /// Why this status was sent.
    pub result: crate::ClipResult,
    /// Current state bits.
    pub flags: crate::StreamersFlags,
    /// Clip codecs the server can encode ([`crate::ClipCodec::bit`]).
    pub codecs: u8,
    /// Video currently held by the replay buffer, in milliseconds.
    pub buffered_ms: u32,
    /// Memory held by the replay buffer, in KiB.
    pub ram_kib: u32,
    /// Length of the last saved clip in milliseconds (`0` if none).
    pub last_clip_ms: u32,
    /// Frames per second delivered to OBS, times ten.
    pub mirror_fps_x10: u16,
    /// Clips saved since the server started (saturating).
    pub saved_clips: u16,
}

/// Any message implemented by the current SnailXR protocol schema.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Message<'a> {
    /// Client handshake proposal.
    ClientHello(ClientHello<'a>),
    /// Server handshake acceptance.
    ServerHello(ServerHello),
    /// Session liveness sample.
    Heartbeat(Heartbeat),
    /// Clock synchronization request.
    ClockSyncRequest(ClockSyncRequest),
    /// Clock synchronization response.
    ClockSyncResponse(ClockSyncResponse),
    /// Complete four-timestamp synchronization sample.
    ClockSyncComplete(ClockSyncComplete),
    /// Latest-state tracking snapshot.
    Tracking(TrackingPacket),
    /// Session shutdown.
    Disconnect(Disconnect),
    /// Stream start transaction.
    StreamStart(StreamStart),
    /// Stream readiness acknowledgement.
    StreamReady(StreamReady),
    /// Encoded video fragment.
    Video(VideoPacket<'a>),
    /// Decoder recovery request.
    KeyframeRequest(KeyframeRequest),
    /// Replaceable cumulative video reception feedback.
    VideoFeedback(VideoFeedback),
    /// Stream stop transaction.
    StreamStop(StreamStop),
    /// Controller haptic vibration pulse.
    HapticFeedback(HapticFeedback),
    /// Replaceable headset per-stage latency telemetry (`v0.5`).
    ClientTelemetry(ClientTelemetry),
    /// Compact `v0.5` source or XOR FEC parity video shard.
    VideoShard(VideoShardPacket<'a>),
    /// Settings request (`v0.7`).
    SettingsQuery(SettingsQuery),
    /// Settings, ranges and revision (`v0.7`).
    SettingsSnapshot(SettingsSnapshot<'a>),
    /// Requested settings changes (`v0.7`).
    SettingsUpdate(SettingsUpdate<'a>),
    /// Outcome of a settings update (`v0.7`).
    SettingsResult(SettingsResult<'a>),
    /// Desktop sources (`v0.7`).
    SourceList(SourceList<'a>),
    /// Desktop source selection (`v0.7`).
    SourceSelect(SourceSelect),
    /// Pointer position (`v0.7`).
    PointerMotion(PointerMotion),
    /// Pointer button edge (`v0.7`).
    PointerButton(PointerButton),
    /// Pointer scroll (`v0.7`).
    PointerScroll(PointerScroll),
    /// Pairing challenge (`v0.7`).
    PairingChallenge(PairingChallenge),
    /// Pairing response (`v0.7`).
    PairingResponse(PairingResponse),
    /// Motion-field chunk (`v0.8`).
    MotionFieldChunk(MotionFieldChunk<'a>),
    /// Synchronous spacewarp counters (`v0.8`).
    SswTelemetry(SswTelemetry),
    /// Bidirectional PCM audio frame (`v0.9`).
    AudioPacket(AudioPacket<'a>),
    /// In-VR desktop overlay visibility and pose (`v0.9`, `DESKTOP_OVERLAY_V1`).
    DesktopOverlay(DesktopOverlay),
    /// Native desktop layer stream (`v0.10`, `DESKTOP_LAYER_V1`).
    DesktopLayerStream(DesktopLayerStream),
    /// Virtual keyboard key press or release (`v0.11`, `KEYBOARD_V1`, RFC-0009).
    KeyEvent(KeyEvent),
    /// Clip replay buffer request (`v0.12`, `STREAMERS_V1`, RFC-0010).
    ClipCommand(ClipCommand),
    /// «Streamers» state report (`v0.12`, `STREAMERS_V1`, RFC-0010).
    StreamersStatus(StreamersStatus),
}

/// Common wire envelope plus one decoded/encodable protocol message.
///
/// `session_id` is zero only for `ClientHello`; every other message requires a
/// nonzero session identity. `version` describes the bytes in this envelope.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Envelope<'a> {
    /// Wire-format version.
    pub version: ProtocolVersion,
    /// Full session identity, or zero before the server assigns one.
    pub session_id: SessionId,
    /// Typed message body.
    pub message: Message<'a>,
}
