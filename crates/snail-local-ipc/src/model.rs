use snail_core::{
    ClockDomain, DurationNs, PoseSample, ReferenceSpaceGeneration, SessionId, TimestampNs,
};

/// Provenance and coordinate meaning of a head pose sent over local IPC.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum PoseSource {
    /// Real head sample originating from the Quest M6 path, expressed in Quest `LOCAL`.
    QuestM6 = 1,
    /// Test-only pose already expressed in the named controlled app base space.
    SyntheticAppSpace = 2,
}

impl PoseSource {
    pub(crate) const fn from_wire(value: u8) -> Option<Self> {
        match value {
            1 => Some(Self::QuestM6),
            2 => Some(Self::SyntheticAppSpace),
            _ => None,
        }
    }
}

/// Why the most recently published pose is no longer usable.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum InvalidationReason {
    /// The network tracking session ended.
    SessionEnded = 1,
    /// The receiver expired the newest tracking sample.
    TrackingExpired = 2,
    /// The source changed reference-space generation.
    ReferenceSpaceChanged = 3,
    /// A fresh headset-to-host clock mapping is not available.
    ClockMappingUnavailable = 4,
    /// The spatial calibration was invalidated or is unavailable.
    SpatialMappingUnavailable = 5,
    /// The local IPC publisher is stopping.
    ServerStopping = 6,
}

impl InvalidationReason {
    pub(crate) const fn from_wire(value: u8) -> Option<Self> {
        match value {
            1 => Some(Self::SessionEnded),
            2 => Some(Self::TrackingExpired),
            3 => Some(Self::ReferenceSpaceChanged),
            4 => Some(Self::ClockMappingUnavailable),
            5 => Some(Self::SpatialMappingUnavailable),
            6 => Some(Self::ServerStopping),
            _ => None,
        }
    }
}

/// One validated head pose and its clock/spatial provenance.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PoseUpdate {
    pub source: PoseSource,
    /// Stable logical source-space identity; never an `XrSpace` handle.
    pub source_space_id: u64,
    pub session_id: SessionId,
    pub sequence: u32,
    pub reference_space_generation: ReferenceSpaceGeneration,
    /// Headset-to-PC mapping revision. This is not the spatial calibration revision.
    pub clock_mapping_revision: u64,
    pub spatial_transform_revision: u64,
    pub observed_at_headset: TimestampNs,
    pub pose_time_headset: TimestampNs,
    pub target_display_time_headset: TimestampNs,
    pub received_at_pc: TimestampNs,
    pub observed_at_pc: TimestampNs,
    pub pose_time_pc: TimestampNs,
    pub target_display_time_pc: TimestampNs,
    pub mapping_uncertainty: DurationNs,
    pub head: PoseSample,
}

impl PoseUpdate {
    /// Validates identities, explicit timestamp domains, and finite pose values.
    pub fn is_well_formed(&self) -> bool {
        self.source_space_id != 0
            && self.session_id.get() != 0
            && self.clock_mapping_revision != 0
            && self.spatial_transform_revision != 0
            && self.observed_at_headset.domain() == ClockDomain::Headset
            && self.pose_time_headset.domain() == ClockDomain::Headset
            && self.target_display_time_headset.domain() == ClockDomain::Headset
            && [
                self.received_at_pc,
                self.observed_at_pc,
                self.pose_time_pc,
                self.target_display_time_pc,
            ]
            .iter()
            .all(|timestamp| timestamp.domain() == ClockDomain::Pc)
            && self.head.pose.is_finite()
            && (!self.head.validity.orientation.is_valid()
                || self.head.pose.has_normalized_orientation(0.02))
    }
}
