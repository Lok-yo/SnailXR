//! Video frame reassembly, v0.6 interleaved XOR FEC recovery, and packet stats.

use std::collections::{BTreeMap, VecDeque};

use snail_core::{FrameId, TimestampNs};
use snail_protocol::fec::{
    parity_group, recover_single_missing_shard, MAX_PARITY_SHARDS_PER_FRAME,
};
use snail_protocol::{
    decode_frame_metadata, CodecId, FrameFlags, FrameMetadata, VideoPacket, VideoShardPacket,
    FRAME_METADATA_LEN, MAX_VIDEO_PACKETS_PER_FRAME, MAX_VIDEO_SHARDS_PER_FRAME,
};

const MAX_INFLIGHT_FRAMES: usize = 16;

/// Summary counters from the video assembler.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct AssemblyReport {
    pub packets_received: u64,
    pub bytes_received: u64,
    pub duplicate_packets: u64,
    pub invalid_packets: u64,
    pub frames_started: u64,
    pub frames_completed: u64,
    pub frames_dropped_incomplete: u64,
    pub frames_dropped_too_old: u64,
    pub keyframes_completed: u64,
    pub metadata_frames: u64,
    pub fec_data_shards: u64,
    pub fec_parity_shards: u64,
    pub fec_groups_recovered: u64,
    pub fec_shards_recovered: u64,
    pub fec_unrecoverable_frames: u64,
    pub last_completed_frame_id: Option<u64>,
    pub max_frame_bytes: usize,
}

/// Complete video access unit emitted after reassembly (and optional FEC recovery).
#[derive(Clone, Debug)]
pub struct CompletedFrame {
    pub frame_id: FrameId,
    pub codec: CodecId,
    pub flags: FrameFlags,
    pub metadata: Option<FrameMetadata>,
    pub payload: Vec<u8>,
    pub first_packet_ns: TimestampNs,
    pub completed_at_ns: TimestampNs,
    pub packet_count: usize,
    pub recovered_with_fec: bool,
    pub fec_recovered_shards: usize,
}

#[derive(Clone, Debug)]
struct LegacyInflight {
    codec: CodecId,
    metadata: FrameMetadata,
    flags: FrameFlags,
    packet_count: u16,
    encoded_frame_len: usize,
    first_packet_ns: TimestampNs,
    chunks: Vec<Option<Vec<u8>>>,
    received_count: u16,
}

#[derive(Clone, Debug)]
struct ShardInflight {
    codec: CodecId,
    flags: FrameFlags,
    payload_total_len: usize,
    data_shards_count: u16,
    parity_shards_count: u16,
    shard_bytes: usize,
    first_packet_ns: TimestampNs,
    /// Padded to `shard_bytes` for clean XOR math when recovering; truncated on completion.
    data_shards: Vec<Option<Vec<u8>>>,
    parity_shards: Vec<Option<Vec<u8>>>,
    received_data: u16,
    received_parity: u16,
    fec_recovered_shards: usize,
}

#[derive(Clone, Debug)]
enum InflightFrame {
    Legacy(LegacyInflight),
    Sharded(ShardInflight),
}

impl InflightFrame {
    fn is_sharded(&self) -> bool {
        matches!(self, Self::Sharded(_))
    }
}

/// Bounded frame reassembler handling both v0.5 [`VideoPacket`] and v0.6 [`VideoShardPacket`] + FEC.
#[derive(Debug)]
pub struct VideoAssembler {
    inflight: BTreeMap<u64, InflightFrame>,
    highest_completed_id: Option<u64>,
    report: AssemblyReport,
}

impl Default for VideoAssembler {
    fn default() -> Self {
        Self::new()
    }
}

impl VideoAssembler {
    pub fn new() -> Self {
        Self {
            inflight: BTreeMap::new(),
            highest_completed_id: None,
            report: AssemblyReport::default(),
        }
    }

    pub const fn report(&self) -> &AssemblyReport {
        &self.report
    }

    /// Feed a legacy v0.5 [`VideoPacket`] (`metadata` lives inline in the packet header).
    pub fn push_legacy(
        &mut self,
        pkt: &VideoPacket<'_>,
        codec: CodecId,
        now_ns: TimestampNs,
    ) -> Option<CompletedFrame> {
        self.report.packets_received = self.report.packets_received.saturating_add(1);
        self.report.bytes_received = self
            .report
            .bytes_received
            .saturating_add(pkt.payload.len() as u64);

        if pkt.packet_count == 0
            || pkt.packet_count > MAX_VIDEO_PACKETS_PER_FRAME
            || pkt.packet_index >= pkt.packet_count
            || pkt.encoded_frame_len == 0
        {
            self.report.invalid_packets = self.report.invalid_packets.saturating_add(1);
            return None;
        }

        let fid = pkt.metadata.frame_id.get();
        if self.highest_completed_id.is_some_and(|done| fid <= done) {
            self.report.frames_dropped_too_old =
                self.report.frames_dropped_too_old.saturating_add(1);
            return None;
        }

        if !self.inflight.contains_key(&fid) {
            self.evict_if_full(fid);
            self.report.frames_started = self.report.frames_started.saturating_add(1);
            self.inflight.insert(
                fid,
                InflightFrame::Legacy(LegacyInflight {
                    codec,
                    metadata: pkt.metadata,
                    flags: pkt.metadata.flags,
                    packet_count: pkt.packet_count,
                    encoded_frame_len: pkt.encoded_frame_len as usize,
                    first_packet_ns: now_ns,
                    chunks: vec![None; usize::from(pkt.packet_count)],
                    received_count: 0,
                }),
            );
        }

        let Some(InflightFrame::Legacy(state)) = self.inflight.get_mut(&fid) else {
            self.report.invalid_packets = self.report.invalid_packets.saturating_add(1);
            return None;
        };

        if state.packet_count != pkt.packet_count
            || state.codec != codec
            || state.encoded_frame_len != pkt.encoded_frame_len as usize
        {
            self.report.invalid_packets = self.report.invalid_packets.saturating_add(1);
            return None;
        }
        state.flags = state.flags.union(pkt.metadata.flags);
        let idx = usize::from(pkt.packet_index);
        if state.chunks[idx].is_some() {
            self.report.duplicate_packets = self.report.duplicate_packets.saturating_add(1);
            return None;
        }
        state.chunks[idx] = Some(pkt.payload.to_vec());
        state.received_count = state.received_count.saturating_add(1);

        if state.received_count < state.packet_count {
            return None;
        }

        let Some(InflightFrame::Legacy(done)) = self.inflight.remove(&fid) else {
            return None;
        };
        self.drop_older_inflight(fid);

        let mut combined = Vec::with_capacity(done.encoded_frame_len);
        for chunk in done.chunks.into_iter().flatten() {
            combined.extend_from_slice(&chunk);
        }
        combined.truncate(done.encoded_frame_len);

        Some(self.finalize_frame(
            done.metadata.frame_id,
            done.codec,
            done.flags,
            Some(done.metadata),
            combined,
            done.first_packet_ns,
            now_ns,
            usize::from(done.packet_count),
            0,
        ))
    }

    /// Feed a compact [`VideoShardPacket`] (data shard or v0.6+ interleaved XOR parity shard).
    pub fn push_shard(
        &mut self,
        pkt: &VideoShardPacket<'_>,
        codec: CodecId,
        now_ns: TimestampNs,
    ) -> Option<CompletedFrame> {
        self.report.packets_received = self.report.packets_received.saturating_add(1);
        self.report.bytes_received = self
            .report
            .bytes_received
            .saturating_add(pkt.payload.len() as u64);

        let total_shards = pkt.data_shards.saturating_add(pkt.parity_shards);
        if pkt.data_shards == 0
            || pkt.shard_bytes == 0
            || pkt.data_shards > MAX_VIDEO_SHARDS_PER_FRAME
            || pkt.parity_shards > MAX_PARITY_SHARDS_PER_FRAME
            || pkt.shard_index >= total_shards
            || (pkt.payload_total_len as usize) <= FRAME_METADATA_LEN
        {
            self.report.invalid_packets = self.report.invalid_packets.saturating_add(1);
            return None;
        }

        let is_parity = pkt.shard_index >= pkt.data_shards;
        if is_parity {
            self.report.fec_parity_shards = self.report.fec_parity_shards.saturating_add(1);
        } else {
            self.report.fec_data_shards = self.report.fec_data_shards.saturating_add(1);
        }

        let fid = pkt.frame_id.get();
        if self.highest_completed_id.is_some_and(|done| fid <= done) {
            // Trailing FEC parity shards arriving after a frame already completed on
            // data shards are expected and must not count as dropped frames.
            if !is_parity {
                self.report.frames_dropped_too_old =
                    self.report.frames_dropped_too_old.saturating_add(1);
            }
            return None;
        }

        if !self.inflight.contains_key(&fid) {
            self.evict_if_full(fid);
            self.report.frames_started = self.report.frames_started.saturating_add(1);
            self.inflight.insert(
                fid,
                InflightFrame::Sharded(ShardInflight {
                    codec,
                    flags: pkt.flags,
                    payload_total_len: pkt.payload_total_len as usize,
                    data_shards_count: pkt.data_shards,
                    parity_shards_count: pkt.parity_shards,
                    shard_bytes: usize::from(pkt.shard_bytes),
                    first_packet_ns: now_ns,
                    data_shards: vec![None; usize::from(pkt.data_shards)],
                    parity_shards: vec![None; usize::from(pkt.parity_shards)],
                    received_data: 0,
                    received_parity: 0,
                    fec_recovered_shards: 0,
                }),
            );
        }

        let Some(InflightFrame::Sharded(state)) = self.inflight.get_mut(&fid) else {
            self.report.invalid_packets = self.report.invalid_packets.saturating_add(1);
            return None;
        };

        if state.data_shards_count != pkt.data_shards
            || state.parity_shards_count != pkt.parity_shards
            || state.payload_total_len != pkt.payload_total_len as usize
            || state.shard_bytes != usize::from(pkt.shard_bytes)
            || state.codec != codec
        {
            self.report.invalid_packets = self.report.invalid_packets.saturating_add(1);
            return None;
        }
        state.flags = state.flags.union(pkt.flags);

        if !is_parity {
            let idx = usize::from(pkt.shard_index);
            if state.data_shards[idx].is_some() {
                self.report.duplicate_packets = self.report.duplicate_packets.saturating_add(1);
                return None;
            }
            let mut padded = vec![0u8; state.shard_bytes];
            let copy_len = pkt.payload.len().min(state.shard_bytes);
            padded[..copy_len].copy_from_slice(&pkt.payload[..copy_len]);
            state.data_shards[idx] = Some(padded);
            state.received_data = state.received_data.saturating_add(1);
        } else {
            let p_idx = usize::from(pkt.shard_index - pkt.data_shards);
            if state.parity_shards[p_idx].is_some() {
                self.report.duplicate_packets = self.report.duplicate_packets.saturating_add(1);
                return None;
            }
            state.parity_shards[p_idx] = Some(pkt.payload.to_vec());
            state.received_parity = state.received_parity.saturating_add(1);
        }

        // Fast path: all data shards arrived directly.
        if state.received_data == state.data_shards_count {
            let total_recovered = state.fec_recovered_shards;
            let Some(InflightFrame::Sharded(done)) = self.inflight.remove(&fid) else {
                return None;
            };
            return self.finish_sharded_frame(pkt.frame_id, done, now_ns, total_recovered);
        }

        // Attempt interleaved XOR FEC recovery if parity shards are available.
        let recovered = Self::try_fec_recovery(state);
        state.fec_recovered_shards = state.fec_recovered_shards.saturating_add(recovered);
        let total_recovered = state.fec_recovered_shards;
        let completed_now = state.received_data == state.data_shards_count;
        if recovered > 0 {
            self.report.fec_groups_recovered = self
                .report
                .fec_groups_recovered
                .saturating_add(recovered as u64);
            self.report.fec_shards_recovered = self
                .report
                .fec_shards_recovered
                .saturating_add(recovered as u64);
        }
        if completed_now {
            let Some(InflightFrame::Sharded(done)) = self.inflight.remove(&fid) else {
                return None;
            };
            return self.finish_sharded_frame(pkt.frame_id, done, now_ns, total_recovered);
        }

        None
    }

    fn try_fec_recovery(state: &mut ShardInflight) -> usize {
        let p_count = state.parity_shards_count;
        if p_count == 0 || state.received_parity == 0 {
            return 0;
        }
        let d_count = state.data_shards_count;
        let shard_bytes = state.shard_bytes;
        if shard_bytes == 0 {
            return 0;
        }

        let mut recovered_total = 0usize;
        for group in 0..p_count {
            let Some(parity) = state.parity_shards[usize::from(group)].as_ref() else {
                continue;
            };
            if parity.len() < shard_bytes {
                continue;
            }
            let mut missing_idx = None;
            let mut missing_count = 0usize;
            for i in 0..d_count {
                if parity_group(i, p_count) == group && state.data_shards[usize::from(i)].is_none()
                {
                    missing_idx = Some(i);
                    missing_count += 1;
                    if missing_count > 1 {
                        break;
                    }
                }
            }
            if missing_count != 1 {
                continue;
            }
            let Some(missing) = missing_idx else {
                continue;
            };
            let mut out = vec![0u8; shard_bytes];
            let ok = recover_single_missing_shard(
                group,
                d_count,
                p_count,
                missing,
                shard_bytes,
                parity,
                &mut out,
                |idx| state.data_shards[usize::from(idx)].as_deref(),
            );
            if ok {
                state.data_shards[usize::from(missing)] = Some(out);
                state.received_data = state.received_data.saturating_add(1);
                recovered_total += 1;
            }
        }
        recovered_total
    }

    fn finish_sharded_frame(
        &mut self,
        frame_id: FrameId,
        done: ShardInflight,
        now_ns: TimestampNs,
        recovered_shards: usize,
    ) -> Option<CompletedFrame> {
        let fid = frame_id.get();
        self.drop_older_inflight(fid);

        let mut logical = Vec::with_capacity(done.data_shards.len() * done.shard_bytes);
        for chunk in done.data_shards.into_iter().flatten() {
            logical.extend_from_slice(&chunk);
        }
        if logical.len() < done.payload_total_len || done.payload_total_len <= FRAME_METADATA_LEN {
            self.report.invalid_packets = self.report.invalid_packets.saturating_add(1);
            return None;
        }
        logical.truncate(done.payload_total_len);

        let Ok(meta) = decode_frame_metadata(&logical[..FRAME_METADATA_LEN]) else {
            self.report.invalid_packets = self.report.invalid_packets.saturating_add(1);
            return None;
        };
        let payload = logical.split_off(FRAME_METADATA_LEN);
        let flags = done.flags.union(meta.flags);

        let total_pkts = usize::from(done.received_data).saturating_sub(recovered_shards)
            + usize::from(done.received_parity);
        Some(self.finalize_frame(
            frame_id,
            done.codec,
            flags,
            Some(meta),
            payload,
            done.first_packet_ns,
            now_ns,
            total_pkts,
            recovered_shards,
        ))
    }

    #[allow(clippy::too_many_arguments)]
    fn finalize_frame(
        &mut self,
        frame_id: FrameId,
        codec: CodecId,
        flags: FrameFlags,
        metadata: Option<FrameMetadata>,
        payload: Vec<u8>,
        first_packet_ns: TimestampNs,
        completed_at_ns: TimestampNs,
        packet_count: usize,
        recovered_shards: usize,
    ) -> CompletedFrame {
        if metadata.is_some() {
            self.report.metadata_frames = self.report.metadata_frames.saturating_add(1);
        }
        if flags.contains(FrameFlags::KEYFRAME) {
            self.report.keyframes_completed = self.report.keyframes_completed.saturating_add(1);
        }
        self.report.frames_completed = self.report.frames_completed.saturating_add(1);
        self.report.last_completed_frame_id = Some(frame_id.get());
        self.report.max_frame_bytes = self.report.max_frame_bytes.max(payload.len());
        self.highest_completed_id = Some(frame_id.get());

        CompletedFrame {
            frame_id,
            codec,
            flags,
            metadata,
            payload,
            first_packet_ns,
            completed_at_ns,
            packet_count,
            recovered_with_fec: recovered_shards > 0,
            fec_recovered_shards: recovered_shards,
        }
    }

    fn evict_if_full(&mut self, incoming_fid: u64) {
        while self.inflight.len() >= MAX_INFLIGHT_FRAMES {
            if let Some((&oldest_id, _)) = self.inflight.first_key_value() {
                if oldest_id == incoming_fid {
                    break;
                }
                if let Some(evicted) = self.inflight.remove(&oldest_id) {
                    self.record_eviction(evicted);
                }
            } else {
                break;
            }
        }
    }

    fn drop_older_inflight(&mut self, completed_fid: u64) {
        let older: Vec<u64> = self
            .inflight
            .keys()
            .copied()
            .filter(|id| *id < completed_fid)
            .collect();
        for id in older {
            if let Some(evicted) = self.inflight.remove(&id) {
                self.record_eviction(evicted);
            }
        }
    }

    fn record_eviction(&mut self, evicted: InflightFrame) {
        self.report.frames_dropped_incomplete =
            self.report.frames_dropped_incomplete.saturating_add(1);
        if evicted.is_sharded() {
            if let InflightFrame::Sharded(s) = evicted {
                if s.parity_shards_count > 0 {
                    self.report.fec_unrecoverable_frames =
                        self.report.fec_unrecoverable_frames.saturating_add(1);
                }
            }
        }
    }
}

/// Sliding packet-arrival tracker used to feed ABR/FEC `VideoFeedback` and gap detection.
#[derive(Debug)]
pub struct VideoPacketTracker {
    window_packets: usize,
    outcomes: VecDeque<bool>,
    received_in_window: usize,
    total_expected: u64,
    total_received: u64,
    total_lost_estimates: u64,
    max_seq_gap: u32,
    last_frame: Option<(u64, u16, u16)>,
}

impl Default for VideoPacketTracker {
    fn default() -> Self {
        Self::new(256)
    }
}

impl VideoPacketTracker {
    pub fn new(window_packets: usize) -> Self {
        Self {
            window_packets: window_packets.max(16),
            outcomes: VecDeque::with_capacity(window_packets.max(16)),
            received_in_window: 0,
            total_expected: 0,
            total_received: 0,
            total_lost_estimates: 0,
            max_seq_gap: 0,
            last_frame: None,
        }
    }

    pub fn note_packet(&mut self, frame_id: u64, packet_index: u16, expected_count: u16) {
        self.total_received = self.total_received.saturating_add(1);
        self.total_expected = self.total_expected.saturating_add(1);
        let mut missing_gap = 0usize;
        let mut advance_last = true;
        if let Some((prev_fid, prev_idx, prev_expected)) = self.last_frame {
            if frame_id < prev_fid {
                // Out-of-order late packet from an earlier frame: don't rewind `last_frame`.
                advance_last = false;
            } else if frame_id == prev_fid {
                if packet_index > prev_idx.saturating_add(1) {
                    missing_gap = usize::from(packet_index - prev_idx - 1);
                } else if packet_index <= prev_idx {
                    advance_last = false;
                }
            } else {
                let prev_tail =
                    usize::from(prev_expected.saturating_sub(prev_idx.saturating_add(1)));
                let cur_head = usize::from(packet_index).min(usize::from(expected_count));
                missing_gap = prev_tail.saturating_add(cur_head);
            }
        }
        if missing_gap > 0 {
            self.max_seq_gap = self.max_seq_gap.max(missing_gap as u32);
            self.total_expected = self.total_expected.saturating_add(missing_gap as u64);
        }
        for _ in 0..missing_gap.min(32) {
            self.push_outcome(false);
            self.total_lost_estimates = self.total_lost_estimates.saturating_add(1);
        }
        self.push_outcome(true);
        if advance_last {
            self.last_frame = Some((frame_id, packet_index, expected_count));
        }
    }

    pub fn note_frame_drop(&mut self, estimated_missing_packets: usize) {
        let n = estimated_missing_packets.clamp(1, 16);
        self.total_expected = self.total_expected.saturating_add(n as u64);
        for _ in 0..n {
            self.push_outcome(false);
            self.total_lost_estimates = self.total_lost_estimates.saturating_add(1);
        }
    }

    /// Estimated packet loss in basis points (`0..=10_000`) over the recent window.
    pub fn loss_bps(&self) -> u16 {
        if self.outcomes.is_empty() {
            return 0;
        }
        let lost = self.outcomes.len().saturating_sub(self.received_in_window);
        let bps = (lost * 10_000) / self.outcomes.len();
        bps.min(10_000) as u16
    }

    pub const fn total_expected(&self) -> u64 {
        self.total_expected
    }

    pub const fn total_received(&self) -> u64 {
        self.total_received
    }

    pub const fn total_shortfall(&self) -> u64 {
        self.total_expected.saturating_sub(self.total_received)
    }

    pub const fn total_lost_estimates(&self) -> u64 {
        self.total_lost_estimates
    }

    pub const fn max_seq_gap(&self) -> u32 {
        self.max_seq_gap
    }

    fn push_outcome(&mut self, received: bool) {
        if self.outcomes.len() >= self.window_packets {
            if let Some(old) = self.outcomes.pop_front() {
                if old {
                    self.received_in_window = self.received_in_window.saturating_sub(1);
                }
            }
        }
        if received {
            self.received_in_window += 1;
        }
        self.outcomes.push_back(received);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use snail_core::{ClockDomain, Pose};
    use snail_protocol::fec::{max_group_size, xor_into};
    use snail_protocol::{encode_frame_metadata, Sequence, StreamId, MAX_VIDEO_SHARD_BYTES};

    fn meta(fid: u64, flags: FrameFlags) -> FrameMetadata {
        FrameMetadata {
            frame_id: FrameId::new(fid),
            config_revision: 1,
            source_time: TimestampNs::new(ClockDomain::Pc, 1_000),
            target_display_time: TimestampNs::new(ClockDomain::Headset, 5_000),
            render_pose_time: TimestampNs::new(ClockDomain::Headset, 4_000),
            render_pose: Pose::IDENTITY,
            reference_space_generation: 1,
            flags,
        }
    }

    #[test]
    fn reassembles_legacy_frame_out_of_order() {
        let mut asm = VideoAssembler::new();
        let stream_id = StreamId::new(1).unwrap();
        let m = meta(10, FrameFlags::KEYFRAME);
        let p1 = VideoPacket {
            sequence: Sequence::new(1),
            stream_id,
            metadata: m,
            packet_index: 1,
            packet_count: 2,
            fragment_offset: 6,
            encoded_frame_len: 11,
            payload: b"WORLD",
        };
        let p0 = VideoPacket {
            sequence: Sequence::new(0),
            stream_id,
            metadata: m,
            packet_index: 0,
            packet_count: 2,
            fragment_offset: 0,
            encoded_frame_len: 11,
            payload: b"HELLO_",
        };
        assert!(asm
            .push_legacy(
                &p1,
                CodecId::AVC,
                TimestampNs::new(ClockDomain::Headset, 100)
            )
            .is_none());
        let done = asm
            .push_legacy(
                &p0,
                CodecId::AVC,
                TimestampNs::new(ClockDomain::Headset, 200),
            )
            .unwrap();
        assert_eq!(done.payload, b"HELLO_WORLD");
        assert_eq!(asm.report().frames_completed, 1);
        assert_eq!(asm.report().keyframes_completed, 1);
    }

    #[test]
    fn recovers_missing_shards_via_interleaved_xor_fec() {
        let stream_id = StreamId::new(1).unwrap();
        let m = meta(1, FrameFlags::KEYFRAME);
        let mut meta_bytes = [0u8; FRAME_METADATA_LEN];
        encode_frame_metadata(m, &mut meta_bytes).unwrap();

        let mut payload = Vec::with_capacity(MAX_VIDEO_SHARD_BYTES * 3 + 123);
        for i in 0..(MAX_VIDEO_SHARD_BYTES * 3 + 123) {
            payload.push(((i * 31) % 251) as u8);
        }

        let mut logical = Vec::with_capacity(FRAME_METADATA_LEN + payload.len());
        logical.extend_from_slice(&meta_bytes);
        logical.extend_from_slice(&payload);

        let shard_bytes = MAX_VIDEO_SHARD_BYTES;
        let data_shards = logical.len().div_ceil(shard_bytes) as u16;
        let parity_shards = 2_u16;
        let group_size = max_group_size(data_shards, parity_shards);

        let mut parity = vec![vec![0u8; shard_bytes]; usize::from(parity_shards)];
        for idx in 0..data_shards {
            let off = usize::from(idx) * shard_bytes;
            let end = (off + shard_bytes).min(logical.len());
            let g = usize::from(parity_group(idx, parity_shards));
            xor_into(&mut parity[g], &logical[off..end]);
        }

        let mut asm = VideoAssembler::new();
        // Drop shard 1 (group 1) AND shard 2 (group 0) — one missing per interleaved group.
        for idx in 0..data_shards {
            if idx == 1 || idx == 2 {
                continue;
            }
            let off = usize::from(idx) * shard_bytes;
            let end = (off + shard_bytes).min(logical.len());
            let pkt = VideoShardPacket {
                sequence: Sequence::new(u32::from(idx)),
                stream_id,
                frame_id: m.frame_id,
                config_revision: m.config_revision,
                target_display_time: m.target_display_time,
                flags: m.flags,
                payload_total_len: logical.len() as u32,
                shard_bytes: shard_bytes as u16,
                data_shards,
                parity_shards,
                group_size,
                shard_index: idx,
                payload: &logical[off..end],
            };
            assert!(asm
                .push_shard(
                    &pkt,
                    CodecId::AVC,
                    TimestampNs::new(ClockDomain::Headset, 1000)
                )
                .is_none());
        }

        let p0_pkt = VideoShardPacket {
            sequence: Sequence::new(100),
            stream_id,
            frame_id: m.frame_id,
            config_revision: m.config_revision,
            target_display_time: m.target_display_time,
            flags: m.flags,
            payload_total_len: logical.len() as u32,
            shard_bytes: shard_bytes as u16,
            data_shards,
            parity_shards,
            group_size,
            shard_index: data_shards,
            payload: &parity[0],
        };
        assert!(asm
            .push_shard(
                &p0_pkt,
                CodecId::AVC,
                TimestampNs::new(ClockDomain::Headset, 1100)
            )
            .is_none());

        let p1_pkt = VideoShardPacket {
            sequence: Sequence::new(101),
            stream_id,
            frame_id: m.frame_id,
            config_revision: m.config_revision,
            target_display_time: m.target_display_time,
            flags: m.flags,
            payload_total_len: logical.len() as u32,
            shard_bytes: shard_bytes as u16,
            data_shards,
            parity_shards,
            group_size,
            shard_index: data_shards + 1,
            payload: &parity[1],
        };
        let done = asm
            .push_shard(
                &p1_pkt,
                CodecId::AVC,
                TimestampNs::new(ClockDomain::Headset, 1200),
            )
            .unwrap();
        assert!(done.recovered_with_fec);
        assert_eq!(done.fec_recovered_shards, 2);
        assert_eq!(done.metadata, Some(m));
        assert_eq!(done.payload, payload);
        assert_eq!(asm.report().fec_shards_recovered, 2);
    }
}
