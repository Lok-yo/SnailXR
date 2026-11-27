//! Transport-independent values used by SnailXR wire messages.

use snail_core::{
    Capabilities, FrameId, Pose, PoseComponentState, PoseSample, PoseValidity, StreamConfiguration,
    TimestampNs,
};

/// The protocol version understood by an endpoint.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ProtocolVersion {
    /// Structurally incompatible protocol generation.
    pub major: u16,
    /// Backwards-compatible protocol revision.
    pub minor: u16,
}

impl ProtocolVersion {
    /// Creates a protocol version.
    pub const fn new(major: u16, minor: u16) -> Self {
        Self { major, minor }
    }
}

/// Sequence number in one logical channel.
///
/// Producers increment this value with wrapping arithmetic. `is_newer_than`
/// uses serial-number arithmetic and is only unambiguous when compared values
/// are less than half the `u32` range apart.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
#[repr(transparent)]
pub struct Sequence(u32);

impl Sequence {
    /// Creates a sequence number.
    pub const fn new(value: u32) -> Self {
        Self(value)
    }

    /// Returns the wire value.
    pub const fn get(self) -> u32 {
        self.0
    }

    /// Advances the sequence, wrapping as specified by serial-number arithmetic.
    pub const fn next(self) -> Self {
        Self(self.0.wrapping_add(1))
    }

    /// Returns whether `self` is newer than `other` within the valid half-range.
    pub const fn is_newer_than(self, other: Self) -> bool {
        let distance = self.0.wrapping_sub(other.0);
        distance != 0 && distance < (1_u32 << 31)
    }
}

impl From<u32> for Sequence {
    fn from(value: u32) -> Self {
        Self::new(value)
    }
}

impl From<Sequence> for u32 {
    fn from(value: Sequence) -> Self {
        value.get()
    }
}

/// Identifies one stream within a session.
///
/// Zero is reserved. A session coordinator must allocate a fresh ID for every
/// stream generation and must not reuse it during that session.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
#[repr(transparent)]
pub struct StreamId(u32);

impl StreamId {
    /// Creates a nonzero stream ID.
    pub const fn new(value: u32) -> Option<Self> {
        if value == 0 {
            None
        } else {
            Some(Self(value))
        }
    }

    /// Returns the wire value.
    pub const fn get(self) -> u32 {
        self.0
    }
}

/// Transport-neutral numeric codec identifier.
///
/// Values are negotiated by endpoints. Zero is reserved; this crate does not
/// link or select a codec backend.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
#[repr(transparent)]
pub struct CodecId(u8);

impl CodecId {
    /// ISO/IEC 14496-10 Advanced Video Coding wire identifier.
    pub const AVC: Self = Self(1);
    /// ISO/IEC 23008-2 High Efficiency Video Coding wire identifier.
    pub const HEVC: Self = Self(2);
    /// Opaque deterministic bytes used only by SnailXR transport laboratories.
    ///
    /// This ID never advertises a decodable production bitstream and must not
    /// be selected outside an explicitly experimental session.
    pub const SYNTHETIC_LAB: Self = Self(64);

    /// Creates a codec ID in the v0.1 range `1..=64`.
    pub const fn new(value: u8) -> Option<Self> {
        if value == 0 || value > 64 {
            None
        } else {
            Some(Self(value))
        }
    }

    /// Returns the wire value.
    pub const fn get(self) -> u8 {
        self.0
    }
}

/// A compact set of codec IDs supported by an endpoint.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(transparent)]
pub struct CodecSet(u64);

impl CodecSet {
    /// An empty set.
    pub const EMPTY: Self = Self(0);

    /// Builds a set from its wire bit representation.
    pub const fn from_bits(bits: u64) -> Self {
        Self(bits)
    }

    /// Returns the wire bit representation.
    pub const fn bits(self) -> u64 {
        self.0
    }

    /// Returns a set containing `codec`.
    pub const fn with(self, codec: CodecId) -> Self {
        Self(self.0 | (1_u64 << (codec.get() - 1)))
    }

    /// Checks whether the set contains `codec`.
    pub const fn contains(self, codec: CodecId) -> bool {
        self.0 & (1_u64 << (codec.get() - 1)) != 0
    }

    /// Returns the codecs present in both sets.
    pub const fn intersection(self, other: Self) -> Self {
        Self(self.0 & other.0)
    }

    /// Returns whether no codecs are present.
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }
}

/// Extensible endpoint feature bits.
///
/// Unknown bits are retained so a newer peer can advertise optional features
/// without making the v0.1 handshake fail.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(transparent)]
pub struct CapabilityFlags(u64);

impl CapabilityFlags {
    /// No optional capabilities.
    pub const NONE: Self = Self(0);
    /// Endpoint can publish or consume headset poses.
    pub const HEAD_POSE: Self = Self(1 << 0);
    /// Endpoint can publish or consume primary-controller poses.
    pub const PRIMARY_CONTROLLER_POSE: Self = Self(1 << 1);
    /// Endpoint can publish or consume controller button/analog snapshots.
    ///
    /// This bit does not guarantee delivery of short-lived input edges. Peers
    /// must ignore [`ControllerState`] input fields unless this capability was
    /// negotiated.
    pub const CONTROLLER_INPUT_SNAPSHOT: Self = Self(1 << 2);
    /// Endpoint supports compact `v0.5` [`crate::VideoShardPacket`] datagrams
    /// (`1420 B` LAN ceiling, single metadata prefix in shard 0, and systematic XOR FEC).
    pub const COMPACT_VIDEO_FEC: Self = Self(1 << 3);
    /// Endpoint generates or recovers `v0.6` interleaved XOR parity
    /// (`parity group = shard_index % parity_shards`).
    ///
    /// Parity may be sent only when the negotiated minor is at least
    /// [`crate::INTERLEAVED_FEC_MINOR`] **and** both peers advertised this bit.
    /// `v0.5` reused the same header fields for two incompatible grouping rules
    /// (contiguous before `df79507`, interleaved after), so a `v0.5` session
    /// carries no parity and a `v0.5` receiver ignores any parity it sees.
    pub const INTERLEAVED_VIDEO_FEC: Self = Self(1 << 4);
    /// Endpoint exchanges `SettingsQuery`, `SettingsSnapshot`,
    /// `SettingsUpdate` and `SettingsResult` (`v0.7`).
    pub const SETTINGS_V1: Self = Self(1 << 5);
    /// Endpoint exchanges `SourceList` and `SourceSelect` and understands
    /// desktop [`crate::StreamContent`] in `StreamStart` (`v0.7`).
    pub const DESKTOP_V1: Self = Self(1 << 6);
    /// Endpoint sends or accepts `PointerMotion`, `PointerButton` and
    /// `PointerScroll` (`v0.7`). A server ignores them until pairing succeeded.
    pub const POINTER_V1: Self = Self(1 << 7);
    /// Endpoint exchanges `PairingChallenge` and `PairingResponse` (`v0.7`).
    pub const PAIRING_V1: Self = Self(1 << 8);
    /// Endpoint exchanges `MotionFieldChunk` and `SswTelemetry` for
    /// synchronous spacewarp (`v0.8`, RFC-0007).
    pub const SSW_V1: Self = Self(1 << 9);
    /// Endpoint sends or receives PC-to-headset downlink [`crate::AudioPacket`]
    /// frames (`v0.9`, RFC-0008).
    pub const AUDIO_V1: Self = Self(1 << 10);
    /// Endpoint sends or receives headset-to-PC microphone uplink
    /// [`crate::AudioPacket`] frames (`v0.9`, RFC-0008).
    pub const MIC_V1: Self = Self(1 << 11);
    /// Endpoint exchanges `DesktopOverlay` to show and position a captured
    /// desktop quad inside an active immersive VR stream (`v0.9`).
    pub const DESKTOP_OVERLAY_V1: Self = Self(1 << 12);
    /// Endpoint streams the in-VR desktop as its own video stream shown on a
    /// native headset layer (`DesktopLayerStream`, `v0.10`) instead of
    /// compositing it into the eyes.
    pub const DESKTOP_LAYER_V1: Self = Self(1 << 13);
    /// Endpoint sends or accepts virtual keyboard `KeyEvent` messages (`v0.11`, RFC-0009).
    pub const KEYBOARD_V1: Self = Self(1 << 14);
    /// Server keeps a clip replay buffer and an OBS mirror controlled with
    /// `ClipCommand`/`StreamersStatus` and settings 29–36 (`v0.12`, RFC-0010).
    /// Bit 15 is left for the estimated body trackers (`BODY_V1`).
    pub const STREAMERS_V1: Self = Self(1 << 16);
    /// Headset sends the synthetic left-hand space drag bits
    /// (`touch_plus_buttons::SPACE_DRAG_HOLD` / `SPACE_DRAG_RESET`) in
    /// `ControllerState.buttons` and the PC moves the world accordingly
    /// (`v0.13`). No new messages. Bit 15 stays reserved for `BODY_V1`.
    pub const SPACE_DRAG_V1: Self = Self(1 << 17);

    /// Builds flags while preserving unknown optional bits.
    pub const fn from_bits(bits: u64) -> Self {
        Self(bits)
    }

    /// Returns all bits, including unknown optional bits.
    pub const fn bits(self) -> u64 {
        self.0
    }

    /// Combines optional feature advertisements.
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    /// Returns whether all bits from `required` are present.
    pub const fn contains(self, required: Self) -> bool {
        self.0 & required.0 == required.0
    }

    /// Returns the optional features supported by both endpoints.
    pub const fn intersection(self, other: Self) -> Self {
        Self(self.0 & other.0)
    }
}

/// Negotiable endpoint capabilities carried by hello messages.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct EndpointCapabilities {
    /// Codec-neutral numeric stream limits.
    pub limits: Capabilities,
    /// Supported codec IDs.
    pub codecs: CodecSet,
    /// Optional behavior supported by this endpoint.
    pub features: CapabilityFlags,
}

impl EndpointCapabilities {
    /// Checks codec and numeric support for a proposed stream configuration.
    ///
    /// This is a pure capability check. Readiness and configuration revision
    /// state remain responsibilities of the session coordinator.
    pub const fn supports(self, configuration: StreamProtocolConfiguration) -> bool {
        self.codecs.contains(configuration.codec) && self.limits.supports(configuration.stream)
    }
}

/// Encoded stereo layout of a complete video image.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum ViewLayout {
    /// One view fills the encoded image.
    Mono = 0,
    /// Left and right views occupy equal horizontal halves.
    StereoSideBySide = 1,
    /// Left and right views occupy equal vertical halves.
    StereoTopBottom = 2,
}

/// A negotiated, revisioned stream configuration.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct StreamProtocolConfiguration {
    /// Codec-neutral numeric configuration.
    pub stream: StreamConfiguration,
    /// Negotiated codec ID.
    pub codec: CodecId,
    /// Encoded image view layout.
    pub view_layout: ViewLayout,
}

/// Validity and provenance bits for a tracked pose.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(transparent)]
pub struct PoseFlags(u16);

impl PoseFlags {
    /// No pose component is valid or actively tracked.
    pub const NONE: Self = Self(0);
    /// Position is valid.
    pub const POSITION_VALID: Self = Self(1 << 0);
    /// Orientation is valid.
    pub const ORIENTATION_VALID: Self = Self(1 << 1);
    /// Linear velocity is valid.
    pub const LINEAR_VELOCITY_VALID: Self = Self(1 << 2);
    /// Angular velocity is valid.
    pub const ANGULAR_VELOCITY_VALID: Self = Self(1 << 3);
    /// Compatibility summary: both position and orientation are actively tracked.
    ///
    /// In v0.1-v0.3 this was the only tracking-provenance bit. In v0.4 it must
    /// equal the conjunction of [`Self::POSITION_TRACKED`] and
    /// [`Self::ORIENTATION_TRACKED`].
    pub const TRACKED: Self = Self(1 << 4);
    /// The pose includes prediction by its source.
    pub const PREDICTED: Self = Self(1 << 5);
    /// Position is actively tracked rather than only inferred.
    pub const POSITION_TRACKED: Self = Self(1 << 6);
    /// Orientation is actively tracked rather than only inferred.
    pub const ORIENTATION_TRACKED: Self = Self(1 << 7);

    pub(crate) const LEGACY_KNOWN_BITS: u16 = (1 << 6) - 1;
    pub(crate) const KNOWN_BITS: u16 = (1 << 8) - 1;

    /// Creates flags only when all bits are defined through v0.4.
    pub const fn from_bits(bits: u16) -> Option<Self> {
        if bits & !Self::KNOWN_BITS == 0 {
            Some(Self(bits))
        } else {
            None
        }
    }

    /// Returns the wire bits.
    pub const fn bits(self) -> u16 {
        self.0
    }

    /// Combines flags.
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    /// Returns whether every requested flag is set.
    pub const fn contains(self, required: Self) -> bool {
        self.0 & required.0 == required.0
    }

    /// Returns whether position is actively tracked.
    ///
    /// The legacy summary bit preserves the v0.1-v0.3 interpretation.
    pub const fn position_tracked(self) -> bool {
        self.contains(Self::POSITION_TRACKED) || self.contains(Self::TRACKED)
    }

    /// Returns whether orientation is actively tracked.
    ///
    /// The legacy summary bit preserves the v0.1-v0.3 interpretation.
    pub const fn orientation_tracked(self) -> bool {
        self.contains(Self::ORIENTATION_TRACKED) || self.contains(Self::TRACKED)
    }
}

/// Pose plus explicit validity/provenance flags.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TrackedPose {
    /// Runtime-neutral pose in SnailXR coordinates.
    pub pose: Pose,
    /// Which components are meaningful and whether prediction was applied.
    pub flags: PoseFlags,
}

impl From<PoseSample> for TrackedPose {
    fn from(sample: PoseSample) -> Self {
        let mut flags = PoseFlags::NONE;
        if sample.validity.position.is_valid() {
            flags = flags.union(PoseFlags::POSITION_VALID);
        }
        if sample.validity.orientation.is_valid() {
            flags = flags.union(PoseFlags::ORIENTATION_VALID);
        }
        if sample.validity.linear_velocity_valid {
            flags = flags.union(PoseFlags::LINEAR_VELOCITY_VALID);
        }
        if sample.validity.angular_velocity_valid {
            flags = flags.union(PoseFlags::ANGULAR_VELOCITY_VALID);
        }
        if sample.validity.position.is_tracked() {
            flags = flags.union(PoseFlags::POSITION_TRACKED);
        }
        if sample.validity.orientation.is_tracked() {
            flags = flags.union(PoseFlags::ORIENTATION_TRACKED);
        }
        if sample.validity.position.is_tracked() && sample.validity.orientation.is_tracked() {
            flags = flags.union(PoseFlags::TRACKED);
        }
        if sample.predicted {
            flags = flags.union(PoseFlags::PREDICTED);
        }

        Self {
            pose: sample.pose,
            flags,
        }
    }
}

impl From<TrackedPose> for PoseSample {
    fn from(value: TrackedPose) -> Self {
        let position = component_state(
            value.flags.contains(PoseFlags::POSITION_VALID),
            value.flags.position_tracked(),
        );
        let orientation = component_state(
            value.flags.contains(PoseFlags::ORIENTATION_VALID),
            value.flags.orientation_tracked(),
        );

        Self {
            pose: value.pose,
            validity: PoseValidity {
                position,
                orientation,
                linear_velocity_valid: value.flags.contains(PoseFlags::LINEAR_VELOCITY_VALID),
                angular_velocity_valid: value.flags.contains(PoseFlags::ANGULAR_VELOCITY_VALID),
            },
            predicted: value.flags.contains(PoseFlags::PREDICTED),
        }
    }
}

const fn component_state(valid: bool, tracked: bool) -> PoseComponentState {
    if !valid {
        PoseComponentState::Invalid
    } else if tracked {
        PoseComponentState::Tracked
    } else {
        PoseComponentState::Valid
    }
}

/// Controller pose and input snapshot carried with tracking.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ControllerState {
    /// Controller identity within the session.
    pub controller_id: snail_core::ControllerId,
    /// Controller pose and validity.
    pub tracked_pose: TrackedPose,
    /// Protocol-neutral digital button bitset.
    ///
    /// A receiver must ignore this unless `CONTROLLER_INPUT_SNAPSHOT` was
    /// negotiated by both endpoints.
    pub buttons: u32,
    /// Analog trigger value in `0.0..=1.0`; capability-gated like `buttons`.
    pub trigger: f32,
    /// Analog grip value in `0.0..=1.0`; capability-gated like `buttons`.
    pub grip: f32,
    /// Thumbstick axes in `-1.0..=1.0`; capability-gated like `buttons`.
    pub thumbstick: [f32; 2],
}

/// Per-frame flags independent of a concrete codec implementation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(transparent)]
pub struct FrameFlags(u16);

impl FrameFlags {
    /// Frame can independently start decoder recovery.
    pub const KEYFRAME: Self = Self(1 << 0);
    /// Later frames may depend on this frame.
    pub const REFERENCE_FRAME: Self = Self(1 << 1);
    /// Frame may be dropped without invalidating decoder references.
    pub const DISCARDABLE: Self = Self(1 << 2);
    /// Codec configuration changes at this frame boundary.
    pub const CONFIG_CHANGED: Self = Self(1 << 3);
    /// Last frame of the stream.
    pub const END_OF_STREAM: Self = Self(1 << 4);

    pub(crate) const KNOWN_BITS: u16 = (1 << 5) - 1;

    /// Creates flags only when all bits are defined by v0.1.
    pub const fn from_bits(bits: u16) -> Option<Self> {
        if bits & !Self::KNOWN_BITS == 0 {
            Some(Self(bits))
        } else {
            None
        }
    }

    /// Returns the wire bits.
    pub const fn bits(self) -> u16 {
        self.0
    }

    /// Combines flags.
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    /// Returns whether every requested flag is set.
    pub const fn contains(self, required: Self) -> bool {
        self.0 & required.0 == required.0
    }
}

/// Metadata repeated in every video fragment so an incomplete frame still has
/// identity and deadline information.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FrameMetadata {
    /// Stable frame identity across the complete pipeline.
    pub frame_id: FrameId,
    /// Configuration revision used to encode the frame.
    pub config_revision: u32,
    /// Time the PC obtained the source frame, in the PC clock domain.
    pub source_time: TimestampNs,
    /// Headset display target, in the headset clock domain.
    pub target_display_time: TimestampNs,
    /// Time represented by `render_pose`, in the headset clock domain.
    pub render_pose_time: TimestampNs,
    /// Pose actually associated with rendering this image.
    pub render_pose: Pose,
    /// Changes whenever recentering changes the reference-space interpretation.
    pub reference_space_generation: u32,
    /// Dependency and recovery properties of this frame.
    pub flags: FrameFlags,
}

/// Why a session ended.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum DisconnectReason {
    /// Normal user- or application-requested shutdown.
    Requested = 0,
    /// Peer did not meet the protocol contract.
    ProtocolError = 1,
    /// Session health timed out.
    Timeout = 2,
    /// Internal endpoint failure.
    InternalError = 3,
}

/// Why the receiver needs an independently decodable frame.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum KeyframeReason {
    /// Decoder state no longer matches the sender.
    DecoderDesync = 0,
    /// A required frame or fragment was lost.
    FrameLoss = 1,
    /// Decoder was reset.
    CodecReset = 2,
    /// Stream is recovering after interruption.
    StreamRecovery = 3,
}

/// Why a stream stopped while the session may remain alive.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum StreamStopReason {
    /// User or application requested the stop.
    Requested = 0,
    /// Runtime stopped producing frames.
    RuntimeStopped = 1,
    /// Network path could not continue the stream.
    NetworkFailure = 2,
    /// Codec path failed.
    CodecFailure = 3,
    /// A new stream generation is required for reconfiguration.
    Reconfigure = 4,
}

#[cfg(test)]
mod tests {
    use snail_core::{
        Capabilities, Pose, PoseComponentState, PoseSample, PoseValidity, StreamConfiguration,
    };

    use super::{
        CapabilityFlags, CodecId, CodecSet, EndpointCapabilities, PoseFlags, Sequence, StreamId,
        StreamProtocolConfiguration, TrackedPose, ViewLayout,
    };

    #[test]
    fn sequence_comparison_handles_wrap_and_reordering() {
        assert!(Sequence::new(11).is_newer_than(Sequence::new(10)));
        assert!(!Sequence::new(9).is_newer_than(Sequence::new(10)));
        assert!(Sequence::new(0).is_newer_than(Sequence::new(u32::MAX)));
        assert!(!Sequence::new(7).is_newer_than(Sequence::new(7)));
        assert!(!Sequence::new(1_u32 << 31).is_newer_than(Sequence::new(0)));
        assert!(!Sequence::new(0).is_newer_than(Sequence::new(1_u32 << 31)));
    }

    #[test]
    fn reserved_identifiers_are_rejected() {
        assert_eq!(StreamId::new(0), None);
        assert_eq!(CodecId::new(0), None);
        assert_eq!(CodecId::new(65), None);
    }

    #[test]
    fn codec_set_has_no_allocation_or_backend_meaning() {
        let first = CodecId::new(1).expect("one is a valid codec ID");
        let last = CodecId::new(64).expect("64 is a valid codec ID");
        let codecs = CodecSet::EMPTY.with(first).with(last);

        assert!(codecs.contains(first));
        assert!(codecs.contains(last));
    }

    #[test]
    fn capability_negotiation_detects_codec_mismatch() {
        let limits = Capabilities::new(4_096, 2_160, 120_000, 100_000_000)
            .expect("nonzero limits are valid");
        let endpoint = EndpointCapabilities {
            limits,
            codecs: CodecSet::EMPTY.with(CodecId::AVC),
            features: CapabilityFlags::NONE,
        };
        let requested = StreamProtocolConfiguration {
            stream: StreamConfiguration::new(3_840, 2_160, 90_000, 80_000_000)
                .expect("nonzero configuration is valid"),
            codec: CodecId::HEVC,
            view_layout: ViewLayout::StereoSideBySide,
        };

        assert!(!endpoint.supports(requested));
        assert!(endpoint
            .codecs
            .intersection(CodecSet::EMPTY.with(CodecId::HEVC))
            .is_empty());
    }

    #[test]
    fn tracking_capability_negotiation_is_optional_and_intersection_based() {
        let quest_with_time_conversion =
            CapabilityFlags::HEAD_POSE.union(CapabilityFlags::PRIMARY_CONTROLLER_POSE);
        let pc = CapabilityFlags::HEAD_POSE
            .union(CapabilityFlags::PRIMARY_CONTROLLER_POSE)
            .union(CapabilityFlags::CONTROLLER_INPUT_SNAPSHOT);
        let negotiated = quest_with_time_conversion.intersection(pc);

        assert!(negotiated.contains(CapabilityFlags::HEAD_POSE));
        assert!(negotiated.contains(CapabilityFlags::PRIMARY_CONTROLLER_POSE));
        assert!(!negotiated.contains(CapabilityFlags::CONTROLLER_INPUT_SNAPSHOT));

        let quest_without_controller_pose = CapabilityFlags::HEAD_POSE;
        assert!(!quest_without_controller_pose
            .intersection(pc)
            .contains(CapabilityFlags::PRIMARY_CONTROLLER_POSE));

        let quest_without_native_time_conversion = CapabilityFlags::NONE;
        assert_eq!(
            quest_without_native_time_conversion.intersection(pc),
            CapabilityFlags::NONE
        );
    }

    #[test]
    fn neutral_pose_state_maps_to_v04_flags_without_contradictions() {
        let sample = PoseSample {
            pose: Pose::IDENTITY,
            validity: PoseValidity {
                position: PoseComponentState::Tracked,
                orientation: PoseComponentState::Valid,
                linear_velocity_valid: true,
                angular_velocity_valid: false,
            },
            predicted: true,
        };
        let wire_pose = TrackedPose::from(sample);

        assert!(wire_pose.flags.contains(PoseFlags::POSITION_VALID));
        assert!(wire_pose.flags.contains(PoseFlags::ORIENTATION_VALID));
        assert!(wire_pose.flags.contains(PoseFlags::POSITION_TRACKED));
        assert!(!wire_pose.flags.contains(PoseFlags::ORIENTATION_TRACKED));
        assert!(!wire_pose.flags.contains(PoseFlags::TRACKED));
        assert!(wire_pose.flags.contains(PoseFlags::PREDICTED));
        assert_eq!(PoseSample::from(wire_pose), sample);

        let both_tracked = TrackedPose::from(PoseSample {
            validity: PoseValidity {
                position: PoseComponentState::Tracked,
                orientation: PoseComponentState::Tracked,
                linear_velocity_valid: false,
                angular_velocity_valid: false,
            },
            ..sample
        });
        assert!(both_tracked.flags.contains(PoseFlags::TRACKED));
    }

    #[test]
    fn legacy_tracking_summary_maps_to_both_component_states() {
        let legacy = TrackedPose {
            pose: Pose::IDENTITY,
            flags: PoseFlags::POSITION_VALID
                .union(PoseFlags::ORIENTATION_VALID)
                .union(PoseFlags::TRACKED),
        };
        let sample = PoseSample::from(legacy);

        assert_eq!(sample.validity.position, PoseComponentState::Tracked);
        assert_eq!(sample.validity.orientation, PoseComponentState::Tracked);
    }
}
