//! Experimental M4 video fragmentation and bounded reassembly.
//!
//! This module deliberately lives in `network-lab`: it validates the future
//! packet boundary without assigning production ownership to protocol or
//! transport crates. The packetizer borrows one caller-owned frame. The
//! assembler performs one bounded coalescing copy because no decoder buffer
//! contract exists yet.

use std::collections::VecDeque;

use snail_core::{ClockDomain, FrameId, TimestampNs};
use snail_protocol::{
    FrameMetadata, Sequence, StreamId, VideoPacket, HEADER_LEN, MAX_ENCODED_FRAME_BYTES,
    MAX_VIDEO_DATA_BYTES, MAX_VIDEO_PACKETS_PER_FRAME, MAX_VIDEO_PAYLOAD_BYTES,
};

/// Conservative complete SnailXR UDP payload used by the M4 experiment.
///
/// This is the application datagram size passed to UDP, including the SnailXR
/// envelope and video metadata but excluding IP/UDP headers. Fragment data is
/// derived by subtracting the current protocol overhead.
pub const APPLICATION_DATAGRAM_LIMIT: usize = 1_200;

const VIDEO_PACKET_FIXED_BYTES: usize = HEADER_LEN + MAX_VIDEO_PAYLOAD_BYTES - MAX_VIDEO_DATA_BYTES;

/// Maximum synthetic encoded bytes retained by the M4 receive experiment.
pub const DEFAULT_ASSEMBLY_STORAGE_BYTES: usize = 128 * 1024;
/// Maximum number of incomplete frames retained simultaneously.
pub const DEFAULT_INCOMPLETE_FRAMES: usize = 2;
const MAX_INCOMPLETE_FRAME_SLOTS: usize = 64;

/// Returns the encoded bytes available after all SnailXR framing.
pub fn fragment_data_limit(maximum_datagram_bytes: usize) -> Result<usize, VideoError> {
    let available = maximum_datagram_bytes
        .checked_sub(VIDEO_PACKET_FIXED_BYTES)
        .ok_or(VideoError::DatagramCannotFitVideoHeader)?;
    let available = available.min(MAX_VIDEO_DATA_BYTES);
    if available == 0 {
        return Err(VideoError::DatagramCannotFitVideoHeader);
    }
    Ok(available)
}

/// Allocation-free view over one caller-owned synthetic encoded frame.
#[derive(Clone, Copy, Debug)]
pub struct VideoPacketizer<'a> {
    frame: &'a [u8],
    stream_id: StreamId,
    metadata: FrameMetadata,
    first_sequence: Sequence,
    fragment_data_bytes: usize,
    packet_count: u16,
}

impl<'a> VideoPacketizer<'a> {
    /// Validates frame and datagram bounds without copying `frame`.
    pub fn new(
        frame: &'a [u8],
        stream_id: StreamId,
        metadata: FrameMetadata,
        first_sequence: Sequence,
        maximum_datagram_bytes: usize,
    ) -> Result<Self, VideoError> {
        if frame.is_empty() || frame.len() > MAX_ENCODED_FRAME_BYTES as usize {
            return Err(VideoError::InvalidFrameLength(frame.len()));
        }
        let fragment_data_bytes = fragment_data_limit(maximum_datagram_bytes)?;
        let packet_count = frame.len().div_ceil(fragment_data_bytes);
        let packet_count =
            u16::try_from(packet_count).map_err(|_| VideoError::TooManyFragments(packet_count))?;
        if packet_count == 0 || packet_count > MAX_VIDEO_PACKETS_PER_FRAME {
            return Err(VideoError::TooManyFragments(usize::from(packet_count)));
        }
        Ok(Self {
            frame,
            stream_id,
            metadata,
            first_sequence,
            fragment_data_bytes,
            packet_count,
        })
    }

    /// Number of fragments in the frozen layout for this frame.
    pub const fn packet_count(self) -> u16 {
        self.packet_count
    }

    /// Encoded payload bytes carried by each non-final fragment.
    #[cfg(test)]
    pub const fn fragment_data_bytes(self) -> usize {
        self.fragment_data_bytes
    }

    /// Returns one borrowed fragment by canonical index.
    pub fn packet(self, index: u16) -> Result<VideoPacket<'a>, VideoError> {
        if index >= self.packet_count {
            return Err(VideoError::FragmentIndexOutOfRange {
                index,
                count: self.packet_count,
            });
        }
        let offset = usize::from(index)
            .checked_mul(self.fragment_data_bytes)
            .ok_or(VideoError::ArithmeticOverflow)?;
        let end = offset
            .checked_add(self.fragment_data_bytes)
            .ok_or(VideoError::ArithmeticOverflow)?
            .min(self.frame.len());
        Ok(VideoPacket {
            sequence: Sequence::new(self.first_sequence.get().wrapping_add(u32::from(index))),
            stream_id: self.stream_id,
            metadata: self.metadata,
            packet_index: index,
            packet_count: self.packet_count,
            fragment_offset: u32::try_from(offset).map_err(|_| VideoError::ArithmeticOverflow)?,
            encoded_frame_len: u32::try_from(self.frame.len())
                .map_err(|_| VideoError::ArithmeticOverflow)?,
            payload: &self.frame[offset..end],
        })
    }
}

/// Explicit bounds for the coalescing assembler experiment.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AssemblerConfig {
    /// Stream generation accepted by this assembler.
    pub stream_id: StreamId,
    /// Configuration revision accepted for the stream.
    pub config_revision: u32,
    /// Canonical payload bytes for every non-final fragment.
    pub fragment_data_bytes: usize,
    /// Maximum number of incomplete frames retained.
    pub max_incomplete_frames: usize,
    /// Aggregate encoded and fragment-bitmap storage bound.
    pub max_storage_bytes: usize,
}

impl AssemblerConfig {
    /// Builds the default M4 experiment bounds for a negotiated datagram size.
    pub fn m4(stream_id: StreamId, config_revision: u32) -> Result<Self, VideoError> {
        if config_revision == 0 {
            return Err(VideoError::InvalidConfiguration("config_revision"));
        }
        Ok(Self {
            stream_id,
            config_revision,
            fragment_data_bytes: fragment_data_limit(APPLICATION_DATAGRAM_LIMIT)?,
            max_incomplete_frames: DEFAULT_INCOMPLETE_FRAMES,
            max_storage_bytes: DEFAULT_ASSEMBLY_STORAGE_BYTES,
        })
    }

    fn validate(self) -> Result<Self, VideoError> {
        if self.config_revision == 0 {
            return Err(VideoError::InvalidConfiguration("config_revision"));
        }
        if self.fragment_data_bytes == 0 || self.fragment_data_bytes > MAX_VIDEO_DATA_BYTES {
            return Err(VideoError::InvalidConfiguration("fragment_data_bytes"));
        }
        if self.max_incomplete_frames == 0
            || self.max_incomplete_frames > MAX_INCOMPLETE_FRAME_SLOTS
        {
            return Err(VideoError::InvalidConfiguration("max_incomplete_frames"));
        }
        if self.max_storage_bytes == 0 {
            return Err(VideoError::InvalidConfiguration("max_storage_bytes"));
        }
        Ok(self)
    }
}

/// Completed contiguous frame owned by the assembler caller.
#[derive(Clone, Debug, PartialEq)]
pub struct AssembledFrame {
    /// Stream generation from every validated fragment.
    pub stream_id: StreamId,
    /// Metadata repeated consistently by every fragment.
    pub metadata: FrameMetadata,
    /// Coalesced synthetic encoded bytes.
    pub bytes: Vec<u8>,
}

/// Disposition of the fragment supplied to [`BoundedFrameAssembler::push`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FragmentDisposition {
    /// New fragment was retained.
    Accepted,
    /// Identical fragment had already been retained.
    Duplicate,
    /// Frame deadline had passed before admission.
    DroppedExpired,
    /// A newer complete frame already made this frame stale.
    DroppedStale,
}

/// One bounded assembler update.
#[derive(Clone, Debug, PartialEq)]
pub struct AssemblyUpdate {
    /// How the supplied fragment was handled.
    pub disposition: FragmentDisposition,
    /// Complete frame produced by this fragment, if any.
    pub completed: Option<AssembledFrame>,
    /// Older incomplete frames discarded after a newer frame completed.
    pub incomplete_frames_dropped: u64,
}

/// Producer-owned bounded assembler counters.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct AssemblyMetrics {
    /// New fragments copied into assembly storage.
    pub accepted_fragments: u64,
    /// Identical fragments observed more than once.
    pub duplicate_fragments: u64,
    /// Frames completed successfully.
    pub completed_frames: u64,
    /// Incomplete frames made stale by a newer complete frame.
    pub dropped_incomplete_frames: u64,
    /// Frames rejected or released after their deadline.
    pub dropped_expired_frames: u64,
    /// Individual fragments rejected after their frame deadline.
    pub expired_fragments: u64,
    /// Incomplete frames evicted to preserve configured capacity.
    pub dropped_capacity_frames: u64,
    /// Current encoded plus fragment-bitmap bytes.
    pub retained_storage_bytes: usize,
    /// Maximum storage observed during this assembler lifetime.
    pub peak_storage_bytes: usize,
    /// Maximum simultaneous incomplete frames observed.
    pub peak_incomplete_frames: usize,
}

/// Bounded, deadline-aware coalescing assembler used only by `network-lab`.
#[derive(Debug)]
pub struct BoundedFrameAssembler {
    config: AssemblerConfig,
    frames: VecDeque<FrameSlot>,
    last_completed: Option<FrameId>,
    metrics: AssemblyMetrics,
}

impl BoundedFrameAssembler {
    /// Creates an empty assembler after validating every bound.
    pub fn new(config: AssemblerConfig) -> Result<Self, VideoError> {
        Ok(Self {
            config: config.validate()?,
            frames: VecDeque::with_capacity(config.max_incomplete_frames),
            last_completed: None,
            metrics: AssemblyMetrics::default(),
        })
    }

    /// Copies one canonical fragment and returns any newly complete frame.
    pub fn push(
        &mut self,
        packet: VideoPacket<'_>,
        now: TimestampNs,
    ) -> Result<AssemblyUpdate, VideoError> {
        self.validate_packet(&packet, now)?;
        self.expire(now);

        if now > packet.metadata.target_display_time {
            self.metrics.expired_fragments = self.metrics.expired_fragments.saturating_add(1);
            return Ok(AssemblyUpdate {
                disposition: FragmentDisposition::DroppedExpired,
                completed: None,
                incomplete_frames_dropped: 0,
            });
        }
        if self
            .last_completed
            .is_some_and(|completed| packet.metadata.frame_id <= completed)
        {
            return Ok(AssemblyUpdate {
                disposition: FragmentDisposition::DroppedStale,
                completed: None,
                incomplete_frames_dropped: 0,
            });
        }

        let frame_position = match self
            .frames
            .iter()
            .position(|frame| frame.metadata.frame_id == packet.metadata.frame_id)
        {
            Some(position) => {
                self.validate_consistency(&self.frames[position], &packet)?;
                position
            }
            None if self
                .frames
                .iter()
                .any(|frame| frame.metadata.frame_id > packet.metadata.frame_id) =>
            {
                return Ok(AssemblyUpdate {
                    disposition: FragmentDisposition::DroppedStale,
                    completed: None,
                    incomplete_frames_dropped: 0,
                });
            }
            None => self.admit_frame(&packet)?,
        };

        let frame = &mut self.frames[frame_position];
        let index = usize::from(packet.packet_index);
        let offset =
            usize::try_from(packet.fragment_offset).map_err(|_| VideoError::ArithmeticOverflow)?;
        let end = offset
            .checked_add(packet.payload.len())
            .ok_or(VideoError::ArithmeticOverflow)?;
        if frame.is_received(index) {
            if frame.data[offset..end] != *packet.payload {
                return Err(VideoError::ConflictingDuplicate);
            }
            self.metrics.duplicate_fragments = self.metrics.duplicate_fragments.saturating_add(1);
            return Ok(AssemblyUpdate {
                disposition: FragmentDisposition::Duplicate,
                completed: None,
                incomplete_frames_dropped: 0,
            });
        }

        frame.data[offset..end].copy_from_slice(packet.payload);
        frame.mark_received(index);
        self.metrics.accepted_fragments = self.metrics.accepted_fragments.saturating_add(1);
        if frame.received_fragments != frame.packet_count {
            return Ok(AssemblyUpdate {
                disposition: FragmentDisposition::Accepted,
                completed: None,
                incomplete_frames_dropped: 0,
            });
        }

        let frame = self
            .frames
            .remove(frame_position)
            .expect("completed frame position was found above");
        self.release_storage(frame.storage_bytes);
        let completed_id = frame.metadata.frame_id;
        self.last_completed = Some(completed_id);
        self.metrics.completed_frames = self.metrics.completed_frames.saturating_add(1);

        let mut incomplete_frames_dropped = 0_u64;
        let mut index = 0;
        while index < self.frames.len() {
            if self.frames[index].metadata.frame_id < completed_id {
                let stale = self.frames.remove(index).expect("index is in range");
                self.release_storage(stale.storage_bytes);
                incomplete_frames_dropped = incomplete_frames_dropped.saturating_add(1);
            } else {
                index += 1;
            }
        }
        self.metrics.dropped_incomplete_frames = self
            .metrics
            .dropped_incomplete_frames
            .saturating_add(incomplete_frames_dropped);

        Ok(AssemblyUpdate {
            disposition: FragmentDisposition::Accepted,
            completed: Some(AssembledFrame {
                stream_id: frame.stream_id,
                metadata: frame.metadata,
                bytes: frame.data,
            }),
            incomplete_frames_dropped,
        })
    }

    /// Current immutable metrics snapshot.
    pub const fn metrics(&self) -> AssemblyMetrics {
        self.metrics
    }

    /// Releases every partial frame when reliable stream control ends.
    pub fn finish_stream(&mut self) -> u64 {
        let dropped = u64::try_from(self.frames.len()).unwrap_or(u64::MAX);
        while let Some(frame) = self.frames.pop_front() {
            self.release_storage(frame.storage_bytes);
        }
        self.metrics.dropped_incomplete_frames = self
            .metrics
            .dropped_incomplete_frames
            .saturating_add(dropped);
        dropped
    }

    fn validate_packet(
        &self,
        packet: &VideoPacket<'_>,
        now: TimestampNs,
    ) -> Result<(), VideoError> {
        if now.domain() != ClockDomain::Headset {
            return Err(VideoError::WrongClockDomain);
        }
        if packet.stream_id != self.config.stream_id {
            return Err(VideoError::WrongStream);
        }
        if packet.metadata.config_revision != self.config.config_revision {
            return Err(VideoError::WrongConfigurationRevision);
        }
        if packet.metadata.target_display_time.domain() != ClockDomain::Headset {
            return Err(VideoError::WrongClockDomain);
        }
        if packet.encoded_frame_len == 0
            || packet.encoded_frame_len > MAX_ENCODED_FRAME_BYTES
            || packet.payload.is_empty()
            || packet.payload.len() > self.config.fragment_data_bytes
        {
            return Err(VideoError::InvalidFragmentLayout);
        }
        let encoded_len = usize::try_from(packet.encoded_frame_len)
            .map_err(|_| VideoError::ArithmeticOverflow)?;
        let expected_count = encoded_len.div_ceil(self.config.fragment_data_bytes);
        if usize::from(packet.packet_count) != expected_count
            || packet.packet_count == 0
            || packet.packet_index >= packet.packet_count
        {
            return Err(VideoError::InvalidFragmentLayout);
        }
        let expected_offset = usize::from(packet.packet_index)
            .checked_mul(self.config.fragment_data_bytes)
            .ok_or(VideoError::ArithmeticOverflow)?;
        let expected_len = self
            .config
            .fragment_data_bytes
            .min(encoded_len.saturating_sub(expected_offset));
        if usize::try_from(packet.fragment_offset).ok() != Some(expected_offset)
            || packet.payload.len() != expected_len
        {
            return Err(VideoError::InvalidFragmentLayout);
        }
        Ok(())
    }

    fn validate_consistency(
        &self,
        frame: &FrameSlot,
        packet: &VideoPacket<'_>,
    ) -> Result<(), VideoError> {
        if frame.stream_id != packet.stream_id
            || frame.metadata != packet.metadata
            || frame.packet_count != packet.packet_count
            || frame.data.len() != packet.encoded_frame_len as usize
        {
            return Err(VideoError::InconsistentFrameMetadata);
        }
        Ok(())
    }

    fn admit_frame(&mut self, packet: &VideoPacket<'_>) -> Result<usize, VideoError> {
        let required_storage = FrameSlot::required_storage(packet)?;
        if required_storage > self.config.max_storage_bytes {
            return Err(VideoError::FrameExceedsStorage {
                required: required_storage,
                maximum: self.config.max_storage_bytes,
            });
        }
        let frame = FrameSlot::new(packet, required_storage)?;
        while self.frames.len() >= self.config.max_incomplete_frames
            || self
                .metrics
                .retained_storage_bytes
                .saturating_add(frame.storage_bytes)
                > self.config.max_storage_bytes
        {
            let evicted = self
                .frames
                .pop_front()
                .expect("capacity pressure implies an existing frame");
            self.release_storage(evicted.storage_bytes);
            self.metrics.dropped_capacity_frames =
                self.metrics.dropped_capacity_frames.saturating_add(1);
        }
        self.metrics.retained_storage_bytes = self
            .metrics
            .retained_storage_bytes
            .saturating_add(frame.storage_bytes);
        self.frames.push_back(frame);
        self.metrics.peak_storage_bytes = self
            .metrics
            .peak_storage_bytes
            .max(self.metrics.retained_storage_bytes);
        self.metrics.peak_incomplete_frames =
            self.metrics.peak_incomplete_frames.max(self.frames.len());
        Ok(self.frames.len() - 1)
    }

    fn expire(&mut self, now: TimestampNs) {
        let mut index = 0;
        while index < self.frames.len() {
            if now > self.frames[index].metadata.target_display_time {
                let expired = self.frames.remove(index).expect("index is in range");
                self.release_storage(expired.storage_bytes);
                self.metrics.dropped_expired_frames =
                    self.metrics.dropped_expired_frames.saturating_add(1);
            } else {
                index += 1;
            }
        }
    }

    fn release_storage(&mut self, bytes: usize) {
        self.metrics.retained_storage_bytes =
            self.metrics.retained_storage_bytes.saturating_sub(bytes);
    }
}

#[derive(Debug)]
struct FrameSlot {
    stream_id: StreamId,
    metadata: FrameMetadata,
    packet_count: u16,
    received_fragments: u16,
    received_words: Vec<u64>,
    data: Vec<u8>,
    storage_bytes: usize,
}

impl FrameSlot {
    fn required_storage(packet: &VideoPacket<'_>) -> Result<usize, VideoError> {
        let frame_bytes = usize::try_from(packet.encoded_frame_len)
            .map_err(|_| VideoError::ArithmeticOverflow)?;
        let word_count = usize::from(packet.packet_count).div_ceil(u64::BITS as usize);
        let bitmap_bytes = word_count
            .checked_mul(std::mem::size_of::<u64>())
            .ok_or(VideoError::ArithmeticOverflow)?;
        frame_bytes
            .checked_add(bitmap_bytes)
            .ok_or(VideoError::ArithmeticOverflow)
    }

    fn new(packet: &VideoPacket<'_>, storage_bytes: usize) -> Result<Self, VideoError> {
        let frame_bytes = usize::try_from(packet.encoded_frame_len)
            .map_err(|_| VideoError::ArithmeticOverflow)?;
        let word_count = usize::from(packet.packet_count).div_ceil(u64::BITS as usize);
        Ok(Self {
            stream_id: packet.stream_id,
            metadata: packet.metadata,
            packet_count: packet.packet_count,
            received_fragments: 0,
            received_words: vec![0; word_count],
            data: vec![0; frame_bytes],
            storage_bytes,
        })
    }

    fn is_received(&self, index: usize) -> bool {
        let word = index / u64::BITS as usize;
        let bit = index % u64::BITS as usize;
        self.received_words[word] & (1_u64 << bit) != 0
    }

    fn mark_received(&mut self, index: usize) {
        let word = index / u64::BITS as usize;
        let bit = index % u64::BITS as usize;
        self.received_words[word] |= 1_u64 << bit;
        self.received_fragments += 1;
    }
}

/// Video experiment configuration or input violated a bounded contract.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum VideoError {
    /// Static configuration field is zero or out of range.
    InvalidConfiguration(&'static str),
    /// Datagram has no room after protocol framing.
    DatagramCannotFitVideoHeader,
    /// Complete synthetic frame is empty or exceeds the protocol limit.
    InvalidFrameLength(usize),
    /// Fragment count cannot be represented by the protocol.
    TooManyFragments(usize),
    /// Requested packet index is outside the frozen frame layout.
    FragmentIndexOutOfRange { index: u16, count: u16 },
    /// Checked size or offset arithmetic overflowed.
    ArithmeticOverflow,
    /// Assembler received a timestamp outside the headset domain.
    WrongClockDomain,
    /// Packet belongs to a different stream generation.
    WrongStream,
    /// Packet belongs to a different configuration revision.
    WrongConfigurationRevision,
    /// Count, offset, or payload size violates the canonical layout.
    InvalidFragmentLayout,
    /// Fragments with one frame ID disagree on immutable metadata.
    InconsistentFrameMetadata,
    /// Duplicate fragment index carried different bytes.
    ConflictingDuplicate,
    /// One frame alone exceeds the configured aggregate storage budget.
    FrameExceedsStorage { required: usize, maximum: usize },
}

impl std::fmt::Display for VideoError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{self:?}")
    }
}

impl std::error::Error for VideoError {}

#[cfg(test)]
mod tests {
    use snail_core::{ClockDomain, FrameId, Pose, TimestampNs};
    use snail_protocol::{FrameFlags, FrameMetadata, Sequence, StreamId};

    use super::{
        fragment_data_limit, AssemblerConfig, BoundedFrameAssembler, FragmentDisposition,
        VideoError, VideoPacketizer, APPLICATION_DATAGRAM_LIMIT,
    };

    const STREAM: StreamId = match StreamId::new(1) {
        Some(value) => value,
        None => panic!("one is nonzero"),
    };

    fn metadata(frame: u64, target: u64) -> FrameMetadata {
        FrameMetadata {
            frame_id: FrameId::new(frame),
            config_revision: 1,
            source_time: TimestampNs::new(ClockDomain::Pc, 10),
            target_display_time: TimestampNs::new(ClockDomain::Headset, target),
            render_pose_time: TimestampNs::new(ClockDomain::Headset, 10),
            render_pose: Pose::IDENTITY,
            reference_space_generation: 1,
            flags: FrameFlags::DISCARDABLE,
        }
    }

    #[test]
    fn packetizer_uses_a_frozen_layout_within_complete_datagram_limit() {
        let data = vec![0x5a; 3_000];
        let packetizer = VideoPacketizer::new(
            &data,
            STREAM,
            metadata(1, 1_000),
            Sequence::new(u32::MAX),
            APPLICATION_DATAGRAM_LIMIT,
        )
        .expect("valid frame must packetize");
        assert_eq!(
            packetizer.fragment_data_bytes(),
            fragment_data_limit(APPLICATION_DATAGRAM_LIMIT).expect("limit is valid")
        );
        assert_eq!(packetizer.packet_count(), 3);
        let first = packetizer.packet(0).expect("first packet exists");
        let second = packetizer.packet(1).expect("second packet exists");
        let last = packetizer.packet(2).expect("last packet exists");
        assert_eq!(first.sequence.get(), u32::MAX);
        assert_eq!(second.sequence.get(), 0);
        assert_eq!(last.fragment_offset as usize, 2 * first.payload.len());
        assert_eq!(
            super::VIDEO_PACKET_FIXED_BYTES + first.payload.len(),
            APPLICATION_DATAGRAM_LIMIT
        );
        assert_eq!(
            last.fragment_offset as usize + last.payload.len(),
            data.len()
        );
    }

    #[test]
    fn assembler_handles_reordering_and_identical_duplicates() {
        let data: Vec<u8> = (0_u16..2_500).map(|value| value as u8).collect();
        let packetizer = VideoPacketizer::new(
            &data,
            STREAM,
            metadata(1, 1_000),
            Sequence::new(10),
            APPLICATION_DATAGRAM_LIMIT,
        )
        .expect("valid frame must packetize");
        let mut assembler = BoundedFrameAssembler::new(
            AssemblerConfig::m4(STREAM, 1).expect("default bounds are valid"),
        )
        .expect("assembler must initialize");
        let now = TimestampNs::new(ClockDomain::Headset, 100);
        let last = packetizer.packet_count() - 1;
        assembler
            .push(packetizer.packet(last).expect("last exists"), now)
            .expect("reordered fragment is valid");
        let first = packetizer.packet(0).expect("first exists");
        assembler.push(first, now).expect("first fragment is valid");
        assert_eq!(
            assembler
                .push(first, now)
                .expect("duplicate is valid")
                .disposition,
            FragmentDisposition::Duplicate
        );
        let completed = assembler
            .push(packetizer.packet(1).expect("middle exists"), now)
            .expect("middle fragment is valid")
            .completed
            .expect("all fragments complete the frame");
        assert_eq!(completed.bytes, data);
        assert_eq!(assembler.metrics().duplicate_fragments, 1);
        assert_eq!(assembler.metrics().retained_storage_bytes, 0);
    }

    #[test]
    fn newer_complete_frame_drops_older_incomplete_frame() {
        let data = vec![7; 2_500];
        let first = VideoPacketizer::new(
            &data,
            STREAM,
            metadata(1, 1_000),
            Sequence::new(0),
            APPLICATION_DATAGRAM_LIMIT,
        )
        .expect("frame one must packetize");
        let second = VideoPacketizer::new(
            &data,
            STREAM,
            metadata(2, 1_000),
            Sequence::new(3),
            APPLICATION_DATAGRAM_LIMIT,
        )
        .expect("frame two must packetize");
        let mut assembler = BoundedFrameAssembler::new(
            AssemblerConfig::m4(STREAM, 1).expect("default bounds are valid"),
        )
        .expect("assembler must initialize");
        let now = TimestampNs::new(ClockDomain::Headset, 100);
        assembler
            .push(first.packet(0).expect("fragment exists"), now)
            .expect("fragment is valid");
        let mut final_update = None;
        for index in 0..second.packet_count() {
            final_update = Some(
                assembler
                    .push(second.packet(index).expect("fragment exists"), now)
                    .expect("fragment is valid"),
            );
        }
        assert_eq!(
            final_update
                .expect("frame has fragments")
                .incomplete_frames_dropped,
            1
        );
        assert_eq!(assembler.metrics().dropped_incomplete_frames, 1);
        assert_eq!(
            assembler
                .push(first.packet(1).expect("late fragment exists"), now)
                .expect("late fragment is a normal drop")
                .disposition,
            FragmentDisposition::DroppedStale
        );
    }

    #[test]
    fn endless_incomplete_frames_remain_count_and_byte_bounded() {
        let data = vec![9; 2_500];
        let config = AssemblerConfig {
            max_incomplete_frames: 2,
            max_storage_bytes: 6_000,
            ..AssemblerConfig::m4(STREAM, 1).expect("default bounds are valid")
        };
        let mut assembler = BoundedFrameAssembler::new(config).expect("custom bounds are valid");
        let now = TimestampNs::new(ClockDomain::Headset, 100);
        for frame in 1..=20 {
            let packetizer = VideoPacketizer::new(
                &data,
                STREAM,
                metadata(frame, 1_000),
                Sequence::new(frame as u32),
                APPLICATION_DATAGRAM_LIMIT,
            )
            .expect("frame must packetize");
            assembler
                .push(packetizer.packet(0).expect("fragment exists"), now)
                .expect("fragment is valid");
        }
        let metrics = assembler.metrics();
        assert!(metrics.peak_incomplete_frames <= 2);
        assert!(metrics.peak_storage_bytes <= 6_000);
        assert_eq!(metrics.dropped_capacity_frames, 18);
    }

    #[test]
    fn reliable_stream_finish_releases_partial_storage() {
        let config = AssemblerConfig::m4(STREAM, 1).expect("configuration is valid");
        let mut assembler = BoundedFrameAssembler::new(config).expect("assembler is valid");
        let data = vec![7_u8; 2_000];
        let packetizer = VideoPacketizer::new(
            &data,
            STREAM,
            metadata(1, 1_000),
            Sequence::new(0),
            APPLICATION_DATAGRAM_LIMIT,
        )
        .expect("frame must packetize");
        assembler
            .push(
                packetizer.packet(0).expect("first fragment exists"),
                TimestampNs::new(ClockDomain::Headset, 1),
            )
            .expect("partial fragment is accepted");
        assert!(assembler.metrics().retained_storage_bytes > 0);

        assert_eq!(assembler.finish_stream(), 1);
        assert_eq!(assembler.metrics().retained_storage_bytes, 0);
        assert_eq!(assembler.metrics().dropped_incomplete_frames, 1);
        assert_eq!(assembler.finish_stream(), 0);
    }

    #[test]
    fn invalid_layout_domain_and_conflicting_duplicate_are_rejected() {
        let data = vec![4; 2_500];
        let packetizer = VideoPacketizer::new(
            &data,
            STREAM,
            metadata(1, 1_000),
            Sequence::new(0),
            APPLICATION_DATAGRAM_LIMIT,
        )
        .expect("frame must packetize");
        let mut assembler = BoundedFrameAssembler::new(
            AssemblerConfig::m4(STREAM, 1).expect("default bounds are valid"),
        )
        .expect("assembler must initialize");
        assert_eq!(
            assembler.push(
                packetizer.packet(0).expect("fragment exists"),
                TimestampNs::new(ClockDomain::Pc, 100),
            ),
            Err(VideoError::WrongClockDomain)
        );
        let now = TimestampNs::new(ClockDomain::Headset, 100);
        let first = packetizer.packet(0).expect("fragment exists");
        assembler.push(first, now).expect("fragment is valid");
        let mut conflicting = first;
        conflicting.payload = &[8; 1_049];
        assert_eq!(
            assembler.push(conflicting, now),
            Err(VideoError::ConflictingDuplicate)
        );
        let mut invalid = packetizer.packet(1).expect("fragment exists");
        invalid.fragment_offset += 1;
        assert_eq!(
            assembler.push(invalid, now),
            Err(VideoError::InvalidFragmentLayout)
        );
    }

    #[test]
    fn deadlines_and_storage_are_checked_before_fragment_retention() {
        let data = vec![4; 2_500];
        let packetizer = VideoPacketizer::new(
            &data,
            STREAM,
            metadata(1, 99),
            Sequence::new(0),
            APPLICATION_DATAGRAM_LIMIT,
        )
        .expect("frame must packetize");
        let tiny = AssemblerConfig {
            max_storage_bytes: 100,
            ..AssemblerConfig::m4(STREAM, 1).expect("default bounds are valid")
        };
        let mut assembler = BoundedFrameAssembler::new(tiny).expect("bounds are valid");
        let expired = assembler
            .push(
                packetizer.packet(0).expect("fragment exists"),
                TimestampNs::new(ClockDomain::Headset, 100),
            )
            .expect("expiry is a normal disposition");
        assert_eq!(expired.disposition, FragmentDisposition::DroppedExpired);
        assert_eq!(assembler.metrics().expired_fragments, 1);
        assert_eq!(assembler.metrics().retained_storage_bytes, 0);

        let packetizer = VideoPacketizer::new(
            &data,
            STREAM,
            metadata(2, 1_000),
            Sequence::new(3),
            APPLICATION_DATAGRAM_LIMIT,
        )
        .expect("frame must packetize");
        assert!(matches!(
            assembler.push(
                packetizer.packet(0).expect("fragment exists"),
                TimestampNs::new(ClockDomain::Headset, 100),
            ),
            Err(VideoError::FrameExceedsStorage {
                required: _,
                maximum: 100
            })
        ));
        assert_eq!(assembler.metrics().retained_storage_bytes, 0);
    }
}
