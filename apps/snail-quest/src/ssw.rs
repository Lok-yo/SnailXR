//! Synchronous spacewarp on the headset, receive side (SSW plan PR-7,
//! RFC-0007 §2).
//!
//! The network thread assembles `MotionFieldChunk` datagrams into decoded
//! fields ([`FieldAssembler`]) and publishes them into a small ring keyed by
//! `frame_id` ([`SswLink`]). The render thread tells the link when a real frame
//! is first shown, which measures how early fields arrive (`field_lead`) and
//! which ones came too late to be useful (`late_field`). Synthesis (PR-8)
//! reads the ring with [`SswLink::field_for`]; nothing here touches rendering.

use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Instant;

use snail_protocol::{MotionFieldChunk, MotionFieldEncoding, MotionFieldFlags, SswTelemetry};
use snail_ssw::{
    decode_payload, Encoding, FieldInfo, FieldShape, MotionField, SswCounters, MAX_MOTION_CHUNKS,
    MOTION_CHUNK_BYTES,
};

/// Fields assembled at once. The server sends one per frame in order, so
/// more than a couple in flight means loss; the oldest is dropped first.
const MAX_INFLIGHT_FIELDS: usize = 4;
/// Completed fields kept for the render thread.
const READY_FIELDS: usize = 4;
/// First-presentation times kept to classify late fields.
const PRESENTED_FRAMES: usize = 8;
/// Lead samples kept for the telemetry median (about 1 s at 90 Hz).
const LEAD_SAMPLES: usize = 96;

/// A decoded field, ready for synthesis.
#[derive(Clone, Debug)]
pub(crate) struct CompletedField {
    pub(crate) info: FieldInfo,
    pub(crate) field: Arc<MotionField>,
}

/// What one chunk did to the assembler.
#[derive(Debug)]
pub(crate) enum ChunkOutcome {
    /// Stored; the field is still incomplete.
    Pending,
    /// The last chunk arrived and the field decoded.
    Completed(CompletedField),
    /// Belongs to a field older than one already completed (reordered tail).
    Stale,
    /// Malformed, duplicated, inconsistent with its field or undecodable.
    Rejected,
}

#[derive(Debug)]
struct Inflight {
    header: ChunkHeader,
    payload: Vec<u8>,
    received: Vec<bool>,
    received_count: u8,
}

/// The 36-byte header minus `chunk_index`: identical in every chunk of a field.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct ChunkHeader {
    frame_id: u64,
    prev_frame_id: u64,
    config_revision: u32,
    source_interval_ns: u32,
    eyes: u8,
    grid_w: u8,
    grid_h: u8,
    block_px: u8,
    quant: u8,
    flags: MotionFieldFlags,
    encoding: MotionFieldEncoding,
    chunk_count: u8,
    payload_total: u16,
}

impl ChunkHeader {
    fn of(chunk: &MotionFieldChunk<'_>) -> Self {
        Self {
            frame_id: chunk.frame_id.get(),
            prev_frame_id: chunk.prev_frame_id.get(),
            config_revision: chunk.config_revision,
            source_interval_ns: chunk.source_interval_ns,
            eyes: chunk.eyes,
            grid_w: chunk.grid_w,
            grid_h: chunk.grid_h,
            block_px: chunk.block_px,
            quant: chunk.quant,
            flags: chunk.flags,
            encoding: chunk.encoding,
            chunk_count: chunk.chunk_count,
            payload_total: chunk.payload_total,
        }
    }
}

/// Reassembles chunks into fields (network thread only).
#[derive(Debug, Default)]
pub(crate) struct FieldAssembler {
    inflight: BTreeMap<u64, Inflight>,
    newest_completed: Option<u64>,
    /// Fields given up incomplete (a newer field completed first or the
    /// in-flight limit pushed them out).
    pub(crate) fields_incomplete: u64,
}

impl FieldAssembler {
    /// Forgets everything (new session or stream).
    #[cfg_attr(not(target_os = "android"), allow(dead_code))]
    pub(crate) fn reset(&mut self) {
        self.inflight.clear();
        self.newest_completed = None;
    }

    /// Adds one chunk. The protocol decoder has already checked the header
    /// ranges and that the chunk carries exactly its share of `payload_total`.
    pub(crate) fn push(&mut self, chunk: &MotionFieldChunk<'_>) -> ChunkOutcome {
        let header = ChunkHeader::of(chunk);
        let frame_id = header.frame_id;
        if self.newest_completed.is_some_and(|done| frame_id <= done) {
            return ChunkOutcome::Stale;
        }
        let total = usize::from(header.payload_total);
        let offset = usize::from(chunk.chunk_index) * MOTION_CHUNK_BYTES;
        if total == 0
            || header.chunk_count == 0
            || usize::from(header.chunk_count) > MAX_MOTION_CHUNKS
            || usize::from(header.chunk_count) != total.div_ceil(MOTION_CHUNK_BYTES)
            || chunk.chunk_index >= header.chunk_count
            || header.prev_frame_id >= frame_id
        {
            return ChunkOutcome::Rejected;
        }
        let expected_len = if chunk.chunk_index + 1 < header.chunk_count {
            MOTION_CHUNK_BYTES
        } else {
            total.saturating_sub(offset)
        };
        if offset + chunk.payload.len() > total || chunk.payload.len() != expected_len {
            return ChunkOutcome::Rejected;
        }
        if !self.inflight.contains_key(&frame_id) {
            if self.inflight.len() >= MAX_INFLIGHT_FIELDS
                && self
                    .inflight
                    .first_key_value()
                    .is_some_and(|(&oldest, _)| frame_id < oldest)
            {
                return ChunkOutcome::Stale;
            }
            while self.inflight.len() >= MAX_INFLIGHT_FIELDS {
                self.inflight.pop_first();
                self.fields_incomplete = self.fields_incomplete.saturating_add(1);
            }
            self.inflight.insert(
                frame_id,
                Inflight {
                    header,
                    payload: vec![0; total],
                    received: vec![false; usize::from(header.chunk_count)],
                    received_count: 0,
                },
            );
        }
        let state = self.inflight.get_mut(&frame_id).expect("inserted above");
        if state.header != header {
            // RFC-0007 §2.1: headers that disagree drop the whole field.
            self.inflight.remove(&frame_id);
            return ChunkOutcome::Rejected;
        }
        let index = usize::from(chunk.chunk_index);
        if state.received[index] {
            return ChunkOutcome::Rejected;
        }
        state.received[index] = true;
        state.received_count += 1;
        state.payload[offset..offset + chunk.payload.len()].copy_from_slice(chunk.payload);
        if state.received_count < header.chunk_count {
            return ChunkOutcome::Pending;
        }
        let done = self.inflight.remove(&frame_id).expect("present above");
        let Some(completed) = decode_field(&done.header, &done.payload) else {
            return ChunkOutcome::Rejected;
        };
        // Anything older than a valid completed field can no longer be shown.
        while self
            .inflight
            .first_key_value()
            .is_some_and(|(&id, _)| id < frame_id)
        {
            self.inflight.pop_first();
            self.fields_incomplete = self.fields_incomplete.saturating_add(1);
        }
        self.newest_completed = Some(frame_id);
        ChunkOutcome::Completed(completed)
    }
}

fn decode_field(header: &ChunkHeader, payload: &[u8]) -> Option<CompletedField> {
    let shape = FieldShape::new(
        header.eyes,
        header.grid_w,
        header.grid_h,
        header.block_px,
        header.quant,
    )
    .ok()?;
    let encoding = match header.encoding {
        MotionFieldEncoding::Raw => Encoding::Raw,
        MotionFieldEncoding::DeltaZeroRun => Encoding::DeltaZeroRun,
    };
    let field = decode_payload(shape, encoding, payload).ok()?;
    Some(CompletedField {
        info: FieldInfo {
            frame_id: header.frame_id,
            prev_frame_id: header.prev_frame_id,
            config_revision: header.config_revision,
            scene_cut: header.flags.contains(MotionFieldFlags::SCENE_CUT),
            source_interval_ns: header.source_interval_ns,
        },
        field: Arc::new(field),
    })
}

#[derive(Debug)]
struct ReadyField {
    completed: CompletedField,
    completed_at: Instant,
    /// Lead already measured (at first presentation or late arrival).
    measured: bool,
}

#[derive(Debug, Default)]
struct Shared {
    ready: VecDeque<ReadyField>,
    /// `(frame_id, first shown)`, oldest first.
    presented: VecDeque<(u64, Instant)>,
    counters: SswCounters,
    lead_us: VecDeque<i32>,
    fields_completed: u64,
    warp_gpu_us: VecDeque<u32>,
}

impl Shared {
    fn push_lead(&mut self, lead_us: i32) {
        if self.lead_us.len() == LEAD_SAMPLES {
            self.lead_us.pop_front();
        }
        self.lead_us.push_back(lead_us);
    }
}

/// Fields shared between the network thread and the render thread.
#[derive(Clone, Debug, Default)]
pub(crate) struct SswLink {
    inner: Arc<LinkInner>,
}

#[derive(Debug, Default)]
struct LinkInner {
    negotiated: AtomicBool,
    mode: AtomicU8,
    current_config_revision: AtomicU32,
    assembler: Mutex<FieldAssembler>,
    shared: Mutex<Shared>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Summary for the periodic log line.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct SswReceiveSummary {
    pub(crate) negotiated: bool,
    pub(crate) fields_completed: u64,
    pub(crate) fields_incomplete: u64,
    pub(crate) late_field: u32,
    pub(crate) chunks_rejected: u32,
    pub(crate) lead_us_p50: Option<i32>,
}

impl SswLink {
    /// Starts a session: forgets the previous one and records whether the
    /// PC agreed to send fields (`SSW_V1` on v0.8+).
    pub(crate) fn begin_session(&self, negotiated: bool) {
        *lock(&self.inner.assembler) = FieldAssembler::default();
        *lock(&self.inner.shared) = Shared::default();
        self.inner.current_config_revision.store(0, Ordering::Release);
        let default_mode = if negotiated {
            snail_ssw::SswMode::Auto as u8
        } else {
            snail_ssw::SswMode::Off as u8
        };
        self.inner.mode.store(default_mode, Ordering::Release);
        self.inner.negotiated.store(negotiated, Ordering::Release);
    }

    /// A new stream: its frame ids may restart, so in-flight and ready
    /// fields and presentation history go; the session counters stay.
    pub(crate) fn begin_stream(&self, config_revision: u32) {
        lock(&self.inner.assembler).reset();
        self.inner
            .current_config_revision
            .store(config_revision, Ordering::Release);
        let mut shared = lock(&self.inner.shared);
        shared.ready.clear();
        shared.presented.clear();
    }

    /// Ends the session; fields of the old one are never shown.
    pub(crate) fn end_session(&self) {
        self.inner.negotiated.store(false, Ordering::Release);
        self.inner
            .mode
            .store(snail_ssw::SswMode::Off as u8, Ordering::Release);
        self.inner.current_config_revision.store(0, Ordering::Release);
        lock(&self.inner.assembler).reset();
        lock(&self.inner.shared).ready.clear();
    }

    /// Whether this session negotiated `SSW_V1`.
    pub(crate) fn negotiated(&self) -> bool {
        self.inner.negotiated.load(Ordering::Acquire)
    }

    /// Sets the active SSW mode reported by the PC (setting 15).
    pub(crate) fn set_mode(&self, mode: snail_ssw::SswMode) {
        self.inner.mode.store(mode as u8, Ordering::Release);
    }

    /// Active SSW mode (`Off` when `SSW_V1` is not negotiated).
    pub(crate) fn mode(&self) -> snail_ssw::SswMode {
        if !self.negotiated() {
            return snail_ssw::SswMode::Off;
        }
        snail_ssw::SswMode::from_setting(self.inner.mode.load(Ordering::Acquire))
            .unwrap_or(snail_ssw::SswMode::Off)
    }

    /// Active stream configuration revision, when known.
    pub(crate) fn current_config_revision(&self) -> Option<u32> {
        let rev = self.inner.current_config_revision.load(Ordering::Acquire);
        (rev != 0).then_some(rev)
    }

    /// Network thread: one received chunk. Returns `false` when it was
    /// rejected (counted for `SswTelemetry::chunks_rejected`).
    pub(crate) fn push_chunk(&self, chunk: &MotionFieldChunk<'_>, now: Instant) -> bool {
        let outcome = lock(&self.inner.assembler).push(chunk);
        match outcome {
            ChunkOutcome::Pending | ChunkOutcome::Stale => true,
            ChunkOutcome::Rejected => {
                lock(&self.inner.shared).counters.note_chunk_rejected();
                false
            }
            ChunkOutcome::Completed(completed) => {
                self.publish(completed, now);
                true
            }
        }
    }

    fn publish(&self, completed: CompletedField, now: Instant) {
        let frame_id = completed.info.frame_id;
        let mut shared = lock(&self.inner.shared);
        shared.fields_completed = shared.fields_completed.saturating_add(1);
        let mut measured = false;
        if let Some(position) = shared.presented.iter().position(|(id, _)| *id == frame_id) {
            // Its frame is already on screen (lead < 0). If a newer frame
            // replaced it, the field is useless: RFC-0007 §2.1 `late_field`.
            let shown_at = shared.presented[position].1;
            let lead_us = -micros(now.saturating_duration_since(shown_at));
            shared.push_lead(lead_us);
            if position + 1 < shared.presented.len() {
                shared.counters.note_late_field();
                return;
            }
            measured = true;
        } else if shared
            .presented
            .back()
            .is_some_and(|(newest, _)| *newest > frame_id)
        {
            // A newer frame is on screen and this one never was.
            shared.counters.note_late_field();
            return;
        }
        if shared.ready.len() == READY_FIELDS {
            shared.ready.pop_front();
        }
        shared.ready.push_back(ReadyField {
            completed,
            completed_at: now,
            measured,
        });
    }

    /// Render thread: a real frame is shown for the first time.
    pub(crate) fn note_presented(&self, frame_id: u64, now: Instant) {
        let mut shared = lock(&self.inner.shared);
        if shared
            .presented
            .back()
            .is_some_and(|(newest, _)| *newest >= frame_id)
        {
            return;
        }
        if shared.presented.len() == PRESENTED_FRAMES {
            shared.presented.pop_front();
        }
        shared.presented.push_back((frame_id, now));
        let lead = shared
            .ready
            .iter_mut()
            .find(|ready| ready.completed.info.frame_id == frame_id && !ready.measured)
            .map(|ready| {
                ready.measured = true;
                micros(now.saturating_duration_since(ready.completed_at))
            });
        if let Some(lead_us) = lead {
            shared.push_lead(lead_us);
        }
        // Fields for frames older than the one now shown are no longer needed.
        shared
            .ready
            .retain(|ready| ready.completed.info.frame_id >= frame_id);
    }

    /// Render thread: the field for `frame_id`, if it is complete.
    pub(crate) fn field_for(&self, frame_id: u64) -> Option<CompletedField> {
        lock(&self.inner.shared)
            .ready
            .iter()
            .find(|ready| ready.completed.info.frame_id == frame_id)
            .map(|ready| ready.completed.clone())
    }

    /// Render thread: counts one refresh decision (PR-8).
    pub(crate) fn record_decision(&self, decision: snail_ssw::Decision) {
        lock(&self.inner.shared).counters.record(decision);
    }

    /// Render thread: GPU time of one synthesized refresh (PR-8).
    #[cfg_attr(not(target_os = "android"), allow(dead_code))]
    pub(crate) fn record_warp_gpu_us(&self, us: u32) {
        let mut shared = lock(&self.inner.shared);
        if shared.warp_gpu_us.len() == LEAD_SAMPLES {
            shared.warp_gpu_us.pop_front();
        }
        shared.warp_gpu_us.push_back(us);
    }

    /// The cumulative counters for the 1 Hz `SswTelemetry` datagram.
    pub(crate) fn telemetry(&self) -> SswTelemetry {
        let shared = lock(&self.inner.shared);
        let c = shared.counters;
        let warp = percentiles(&shared.warp_gpu_us);
        SswTelemetry {
            synth_frames: c.synth_frames,
            real_frames: c.real_frames,
            skip_no_field: c.skip_no_field,
            skip_scene_cut: c.skip_scene_cut,
            skip_revision: c.skip_revision,
            skip_ratio: c.skip_ratio,
            skip_prev_mismatch: c.skip_prev_mismatch,
            late_field: c.late_field,
            chunks_rejected: c.chunks_rejected,
            warp_gpu_us_p50: warp.map_or(0, |(p50, _)| p50),
            warp_gpu_us_p95: warp.map_or(0, |(_, p95)| p95),
            field_lead_us_p50: median_i32(&shared.lead_us).unwrap_or(0),
        }
    }

    /// Values for the periodic log line.
    pub(crate) fn summary(&self) -> SswReceiveSummary {
        let fields_incomplete = lock(&self.inner.assembler).fields_incomplete;
        let shared = lock(&self.inner.shared);
        SswReceiveSummary {
            negotiated: self.negotiated(),
            fields_completed: shared.fields_completed,
            fields_incomplete,
            late_field: shared.counters.late_field,
            chunks_rejected: shared.counters.chunks_rejected,
            lead_us_p50: median_i32(&shared.lead_us),
        }
    }
}

/// What the render thread knows about the decoded frame it is about to show.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct ShownFrame {
    pub(crate) frame_id: u64,
    pub(crate) config_revision: u32,
    pub(crate) reference_space_generation: u32,
    pub(crate) keyframe: bool,
    pub(crate) config_changed: bool,
}

impl ShownFrame {
    #[cfg_attr(not(target_os = "android"), allow(dead_code))]
    pub(crate) fn from_metadata(metadata: &snail_protocol::FrameMetadata) -> Self {
        use snail_protocol::FrameFlags;
        Self {
            frame_id: metadata.frame_id.get(),
            config_revision: metadata.config_revision,
            reference_space_generation: metadata.reference_space_generation,
            keyframe: metadata.flags.contains(FrameFlags::KEYFRAME),
            config_changed: metadata.flags.contains(FrameFlags::CONFIG_CHANGED),
        }
    }
}

/// A warp the render thread should draw this refresh.
#[derive(Clone, Debug)]
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub(crate) struct WarpPlan {
    pub(crate) field: Arc<MotionField>,
    pub(crate) ratio: f32,
}

/// Per-refresh SSW decisions of the render thread (RFC-0007 §4.1).
///
/// One deliberate difference from the RFC formula: `r` is measured from the
/// display time at which the frame on screen was **first shown**, not from
/// its `render_pose_time`. The headset predicts poses far ahead for the PC
/// (Wi-Fi horizon), so `render_pose_time` is later than the refreshes that
/// show the frame and `r` would never be positive. What matters for smooth
/// motion is how far the display advanced since the frame appeared, in units
/// of the interval between real frames: 0.5 for every other refresh at half
/// rate.
#[derive(Debug, Default)]
pub(crate) struct SswPresenter {
    current: Option<(ShownFrame, u64)>,
    previous_real: Option<u64>,
}

impl SswPresenter {
    /// Forgets the frames shown (stream or session change).
    #[cfg_attr(not(target_os = "android"), allow(dead_code))]
    pub(crate) fn reset(&mut self) {
        *self = Self::default();
    }

    /// One refresh showing `frame_id` (and `frame` metadata when available)
    /// at `display_ns` (headset clock). Returns the warp to draw, if any, and
    /// records the decision on `link`.
    pub(crate) fn on_refresh(
        &mut self,
        link: &SswLink,
        frame_id: u64,
        frame: Option<ShownFrame>,
        current_reference_space_generation: u32,
        display_ns: u64,
        now: Instant,
    ) -> Option<WarpPlan> {
        let new_real = self
            .current
            .is_none_or(|(shown, _)| shown.frame_id != frame_id);
        if new_real {
            let previous = self.current.map(|(shown, _)| shown.frame_id);
            if previous.is_some_and(|prev_id| frame_id < prev_id) {
                // Frame ids went back: a new stream.
                self.previous_real = None;
            } else {
                self.previous_real = previous;
            }
            link.note_presented(frame_id, now);
            let Some(frame) = frame else {
                self.current = None;
                return None;
            };
            self.current = Some((frame, display_ns));
        } else if let Some(frame) = frame {
            if let Some((shown, _)) = self.current.as_mut() {
                *shown = frame;
            }
        }
        let (shown, first_display_ns) = self.current?;
        let mode = link.mode();
        let completed = if new_real {
            None
        } else {
            link.field_for(shown.frame_id)
        };
        let current_config_revision = link
            .current_config_revision()
            .unwrap_or(shown.config_revision);
        let current_reference_space_generation = if current_reference_space_generation != 0 {
            current_reference_space_generation
        } else {
            shown.reference_space_generation
        };
        let decision = snail_ssw::decide(&snail_ssw::RefreshContext {
            mode,
            new_real_frame_ready: new_real,
            presented: Some(snail_ssw::PresentedFrame {
                frame_id: shown.frame_id,
                previous_real_frame_id: self.previous_real,
                render_pose_time_ns: first_display_ns,
                config_revision: shown.config_revision,
                reference_space_generation: shown.reference_space_generation,
                keyframe: shown.keyframe,
                config_changed: shown.config_changed,
            }),
            field: completed.as_ref().map(|c| c.info),
            current_config_revision,
            current_reference_space_generation,
            predicted_display_time_ns: display_ns,
        });
        if mode != snail_ssw::SswMode::Off {
            link.record_decision(decision);
        }
        match (decision, completed) {
            (snail_ssw::Decision::Synthesize { ratio }, Some(completed)) => Some(WarpPlan {
                field: completed.field,
                ratio,
            }),
            _ => None,
        }
    }
}

fn micros(duration: std::time::Duration) -> i32 {
    i32::try_from(duration.as_micros()).unwrap_or(i32::MAX)
}

fn median_i32(samples: &VecDeque<i32>) -> Option<i32> {
    if samples.is_empty() {
        return None;
    }
    let mut sorted: Vec<i32> = samples.iter().copied().collect();
    sorted.sort_unstable();
    Some(sorted[sorted.len() / 2])
}

fn percentiles(samples: &VecDeque<u32>) -> Option<(u32, u32)> {
    if samples.is_empty() {
        return None;
    }
    let mut sorted: Vec<u32> = samples.iter().copied().collect();
    sorted.sort_unstable();
    let p95 = (sorted.len() * 95).div_ceil(100).saturating_sub(1);
    Some((sorted[sorted.len() / 2], sorted[p95]))
}

#[cfg(test)]
mod tests {
    use super::*;
    use snail_core::FrameId;
    use snail_ssw::encode_payload;
    use std::time::Duration;

    fn field(seed: i8) -> MotionField {
        let shape = FieldShape::new(2, 40, 30, 16, 2).unwrap();
        let mut field = MotionField::zeroed(shape);
        for by in 0..30 {
            for bx in 0..40 {
                // Noisy enough that the payload needs several chunks.
                let v = seed.wrapping_add((bx * 7 + by * 13) as i8);
                field.set(0, bx, by, [v, v.wrapping_mul(3)], (bx % 4) as u8);
                field.set(1, bx, by, [v.wrapping_neg(), v], 3);
            }
        }
        field
    }

    /// Splits a field into chunk payloads, `payload_total` and `chunk_count`.
    fn chunks(field: &MotionField) -> (Vec<Vec<u8>>, u16, u8) {
        let payload = encode_payload(field, Encoding::Raw);
        let parts: Vec<Vec<u8>> = payload
            .chunks(MOTION_CHUNK_BYTES)
            .map(<[u8]>::to_vec)
            .collect();
        let count = parts.len() as u8;
        (parts, payload.len() as u16, count)
    }

    fn chunk<'a>(
        frame_id: u64,
        prev: u64,
        index: u8,
        count: u8,
        total: u16,
        payload: &'a [u8],
    ) -> MotionFieldChunk<'a> {
        MotionFieldChunk {
            frame_id: FrameId::new(frame_id),
            prev_frame_id: FrameId::new(prev),
            config_revision: 7,
            source_interval_ns: 22_222_222,
            eyes: 2,
            grid_w: 40,
            grid_h: 30,
            block_px: 16,
            quant: 2,
            flags: MotionFieldFlags::HEAD_COMPENSATED,
            encoding: MotionFieldEncoding::Raw,
            chunk_index: index,
            chunk_count: count,
            payload_total: total,
            payload,
        }
    }

    /// Sends the chunks of a field for `frame_id`; `order = None` sends all.
    fn deliver(
        link: &SswLink,
        frame_id: u64,
        prev: u64,
        order: Option<&[usize]>,
        now: Instant,
    ) -> bool {
        let source = field(frame_id as i8);
        let (parts, total, count) = chunks(&source);
        let all: Vec<usize> = (0..usize::from(count)).collect();
        let mut ok = true;
        for &i in order.unwrap_or(&all) {
            ok &= link.push_chunk(
                &chunk(frame_id, prev, i as u8, count, total, &parts[i]),
                now,
            );
        }
        ok
    }

    #[test]
    fn out_of_order_chunks_assemble_into_the_sent_field() {
        let link = SswLink::default();
        link.begin_session(true);
        let source = field(5);
        let (parts, _, count) = chunks(&source);
        assert!(count >= 3, "test field must span several chunks");
        let order: Vec<usize> = (0..usize::from(count)).rev().collect();
        assert!(deliver(&link, 5, 4, Some(&order), Instant::now()));
        let got = link.field_for(5).expect("complete");
        assert_eq!(got.info.prev_frame_id, 4);
        assert_eq!(got.info.config_revision, 7);
        assert!(!got.info.scene_cut);
        assert_eq!(got.field.vectors(), source.vectors());
        assert_eq!(got.field.confidence(), source.confidence());
        assert_eq!(parts.len(), usize::from(count));
        assert_eq!(link.summary().fields_completed, 1);
    }

    #[test]
    fn a_missing_chunk_never_publishes_a_field() {
        let link = SswLink::default();
        link.begin_session(true);
        assert!(deliver(&link, 5, 4, Some(&[0, 2]), Instant::now()));
        assert!(link.field_for(5).is_none());
        // The next field completing gives the incomplete one up.
        assert!(deliver(&link, 6, 5, None, Instant::now()));
        assert!(link.field_for(6).is_some());
        assert_eq!(link.summary().fields_incomplete, 1);
    }

    #[test]
    fn mismatched_headers_drop_the_whole_field() {
        let link = SswLink::default();
        link.begin_session(true);
        let source = field(5);
        let (parts, total, count) = chunks(&source);
        assert!(link.push_chunk(&chunk(5, 4, 0, count, total, &parts[0]), Instant::now()));
        let mut other = chunk(5, 4, 1, count, total, &parts[1]);
        other.config_revision = 8;
        assert!(!link.push_chunk(&other, Instant::now()));
        for i in 1..count {
            link.push_chunk(
                &chunk(5, 4, i, count, total, &parts[usize::from(i)]),
                Instant::now(),
            );
        }
        assert!(
            link.field_for(5).is_none(),
            "chunk 0 was discarded with the field"
        );
        assert_eq!(link.telemetry().chunks_rejected, 1);
    }

    #[test]
    fn duplicates_and_bad_indices_are_rejected() {
        let link = SswLink::default();
        link.begin_session(true);
        let source = field(5);
        let (parts, total, count) = chunks(&source);
        assert!(link.push_chunk(&chunk(5, 4, 0, count, total, &parts[0]), Instant::now()));
        assert!(!link.push_chunk(&chunk(5, 4, 0, count, total, &parts[0]), Instant::now()));
        assert!(!link.push_chunk(&chunk(5, 4, count, count, total, &parts[0]), Instant::now()));
        assert!(!link.push_chunk(&chunk(5, 5, 0, 1, 2, &[0, 0]), Instant::now()));
        assert_eq!(link.telemetry().chunks_rejected, 3);
    }

    #[test]
    fn chunks_of_an_already_completed_field_are_ignored() {
        let link = SswLink::default();
        link.begin_session(true);
        let (parts, total, count) = chunks(&field(5));
        deliver(&link, 6, 5, None, Instant::now());
        // A reordered chunk of field 5 arrives after field 6 completed.
        assert!(link.push_chunk(&chunk(5, 4, 0, count, total, &parts[0]), Instant::now()));
        assert_eq!(link.telemetry().chunks_rejected, 0);
    }

    #[test]
    fn lead_is_positive_when_the_field_beats_its_frame() {
        let link = SswLink::default();
        link.begin_session(true);
        let t0 = Instant::now();
        deliver(&link, 5, 4, None, t0);
        link.note_presented(5, t0 + Duration::from_micros(2_500));
        let tel = link.telemetry();
        assert_eq!(tel.field_lead_us_p50, 2_500);
        assert_eq!(tel.late_field, 0);
    }

    #[test]
    fn a_field_after_its_frame_left_the_screen_is_late() {
        let link = SswLink::default();
        link.begin_session(true);
        let t0 = Instant::now();
        link.note_presented(5, t0);
        link.note_presented(6, t0 + Duration::from_millis(11));
        deliver(&link, 5, 4, None, t0 + Duration::from_millis(12));
        assert!(link.field_for(5).is_none());
        let tel = link.telemetry();
        assert_eq!(tel.late_field, 1);
        assert_eq!(tel.field_lead_us_p50, -12_000);
    }

    #[test]
    fn a_field_for_the_frame_on_screen_is_kept_with_negative_lead() {
        let link = SswLink::default();
        link.begin_session(true);
        let t0 = Instant::now();
        link.note_presented(5, t0);
        deliver(&link, 5, 4, None, t0 + Duration::from_millis(3));
        assert!(link.field_for(5).is_some());
        let tel = link.telemetry();
        assert_eq!(tel.late_field, 0);
        assert_eq!(tel.field_lead_us_p50, -3_000);
        // Presenting it again does not measure twice.
        link.note_presented(5, t0 + Duration::from_millis(20));
        assert_eq!(link.telemetry().field_lead_us_p50, -3_000);
    }

    #[test]
    fn a_new_session_forgets_fields_and_counters() {
        let link = SswLink::default();
        link.begin_session(true);
        deliver(&link, 5, 4, None, Instant::now());
        link.push_chunk(&chunk(9, 9, 0, 1, 2, &[0, 0]), Instant::now());
        link.begin_session(false);
        assert!(!link.negotiated());
        assert!(link.field_for(5).is_none());
        assert_eq!(link.telemetry(), SswTelemetry::default());
        // Frame ids restart with a new stream.
        link.begin_session(true);
        deliver(&link, 2, 1, None, Instant::now());
        assert!(link.field_for(2).is_some());
    }

    fn shown(frame_id: u64) -> ShownFrame {
        ShownFrame {
            frame_id,
            config_revision: 7,
            reference_space_generation: 1,
            keyframe: false,
            config_changed: false,
        }
    }

    const REFRESH_NS: u64 = 11_111_111;

    #[test]
    fn half_rate_alternates_real_and_synthesized_refreshes() {
        let link = SswLink::default();
        link.begin_session(true);
        let mut presenter = SswPresenter::default();
        let t0 = Instant::now();
        // Real frames 4, 5, 6 every other refresh (interval 22.2 ms), each
        // field measuring from the previous one.
        let mut warps = Vec::new();
        for (refresh, frame) in [4, 4, 5, 5, 6, 6].into_iter().enumerate() {
            if refresh % 2 == 0 && frame > 4 {
                deliver(&link, frame, frame - 1, None, t0);
            }
            let display = 1_000_000_000 + refresh as u64 * REFRESH_NS;
            warps.push(presenter.on_refresh(&link, frame, Some(shown(frame)), 1, display, t0));
        }
        // Frame 4 has no field; 5 and 6 are warped half an interval.
        assert!(warps[0].is_none() && warps[1].is_none());
        for i in [3, 5] {
            let ratio = warps[i].as_ref().expect("synthesized").ratio;
            assert!((ratio - 0.5).abs() < 0.01, "ratio {ratio}");
        }
        assert!(warps[2].is_none() && warps[4].is_none(), "real refreshes");
        let tel = link.telemetry();
        assert_eq!(
            (tel.real_frames, tel.synth_frames, tel.skip_no_field),
            (3, 2, 1)
        );
    }

    #[test]
    fn a_field_from_a_frame_never_shown_is_not_used() {
        let link = SswLink::default();
        link.begin_session(true);
        let mut presenter = SswPresenter::default();
        let t0 = Instant::now();
        presenter.on_refresh(&link, 4, Some(shown(4)), 1, 1_000, t0);
        // Frame 5 was lost; 6 measures motion from 5.
        deliver(&link, 6, 5, None, t0);
        presenter.on_refresh(&link, 6, Some(shown(6)), 1, 1_000 + 2 * REFRESH_NS, t0);
        let warp = presenter.on_refresh(&link, 6, Some(shown(6)), 1, 1_000 + 3 * REFRESH_NS, t0);
        assert!(warp.is_none());
        assert_eq!(link.telemetry().skip_prev_mismatch, 1);
    }

    #[test]
    fn without_ssw_nothing_is_counted_or_warped() {
        let link = SswLink::default();
        link.begin_session(false);
        let mut presenter = SswPresenter::default();
        let t0 = Instant::now();
        assert!(presenter
            .on_refresh(&link, 4, Some(shown(4)), 1, 1_000, t0)
            .is_none());
        assert!(presenter
            .on_refresh(&link, 4, Some(shown(4)), 1, 2_000, t0)
            .is_none());
        assert_eq!(link.telemetry(), SswTelemetry::default());
    }

    #[test]
    fn a_stall_longer_than_an_interval_stops_warping() {
        let link = SswLink::default();
        link.begin_session(true);
        let mut presenter = SswPresenter::default();
        let t0 = Instant::now();
        presenter.on_refresh(&link, 4, Some(shown(4)), 1, 0, t0);
        deliver(&link, 5, 4, None, t0);
        presenter.on_refresh(&link, 5, Some(shown(5)), 1, 10 * REFRESH_NS, t0);
        // The field's interval is two refreshes: r = 0.5, 1, then 1.5.
        for (refresh, warped) in [(11, true), (12, true), (13, false)] {
            let warp = presenter.on_refresh(&link, 5, Some(shown(5)), 1, refresh * REFRESH_NS, t0);
            assert_eq!(warp.is_some(), warped, "refresh {refresh}");
        }
        assert_eq!(link.telemetry().skip_ratio, 1);
    }

    #[test]
    fn warp_percentiles_feed_telemetry() {
        let link = SswLink::default();
        link.begin_session(true);
        for us in 1..=100 {
            link.record_warp_gpu_us(us);
        }
        let tel = link.telemetry();
        // The newest 96 samples are 5..=100.
        assert_eq!(tel.warp_gpu_us_p50, 53);
        assert_eq!(tel.warp_gpu_us_p95, 96);
    }

    #[test]
    fn corrupt_completed_field_does_not_poison_newer_or_older_fields() {
        let link = SswLink::default();
        link.begin_session(true);
        // Frame 4 is in flight with 1 of 2 chunks received.
        let (parts4, total4, count4) = chunks(&field(4));
        assert!(link.push_chunk(&chunk(4, 3, 0, count4, total4, &parts4[0]), Instant::now()));
        // Frame 5 finishes with invalid DeltaZeroRun payload (cannot decode).
        let bad = [0x7F_u8; 4];
        assert!(!link.push_chunk(
            &MotionFieldChunk {
                encoding: MotionFieldEncoding::DeltaZeroRun,
                ..chunk(5, 4, 0, 1, bad.len() as u16, &bad)
            },
            Instant::now(),
        ));
        assert_eq!(link.telemetry().chunks_rejected, 1);
        assert_eq!(link.summary().fields_incomplete, 0);
        // Frame 4 can still finish and is not marked stale.
        for i in 1..count4 {
            assert!(link.push_chunk(
                &chunk(4, 3, i, count4, total4, &parts4[usize::from(i)]),
                Instant::now(),
            ));
        }
        assert!(link.field_for(4).is_some());
        // `begin_session` clears `fields_incomplete` too.
        assert!(link.push_chunk(&chunk(6, 5, 0, count4, total4, &parts4[0]), Instant::now()));
        assert!(deliver(&link, 7, 6, None, Instant::now()));
        assert_eq!(link.summary().fields_incomplete, 1);
        link.begin_session(true);
        assert_eq!(link.summary().fields_incomplete, 0);
    }

    #[test]
    fn stale_chunk_does_not_evict_newer_inflight_fields() {
        let link = SswLink::default();
        link.begin_session(true);
        let (parts, total, count) = chunks(&field(10));
        for fid in 10_u64..14 {
            assert!(link.push_chunk(&chunk(fid, fid - 1, 0, count, total, &parts[0]), Instant::now()));
        }
        // Older frame 9 arriving when inflight is full must not evict 10..13.
        assert!(link.push_chunk(&chunk(9, 8, 0, count, total, &parts[0]), Instant::now()));
        assert_eq!(link.summary().fields_incomplete, 0);
        for i in 1..count {
            assert!(link.push_chunk(
                &chunk(10, 9, i, count, total, &parts[usize::from(i)]),
                Instant::now(),
            ));
        }
        assert!(link.field_for(10).is_some());
    }

    #[test]
    fn recenter_mode_off_and_cached_metadata_are_honored() {
        let link = SswLink::default();
        link.begin_session(true);
        link.begin_stream(7);
        let mut presenter = SswPresenter::default();
        let t0 = Instant::now();
        presenter.on_refresh(&link, 4, Some(shown(4)), 1, 0, t0);
        deliver(&link, 5, 4, None, t0);
        presenter.on_refresh(&link, 5, Some(shown(5)), 1, 2 * REFRESH_NS, t0);
        // Repeated refresh without fresh metadata reuses cached ShownFrame.
        assert!(presenter
            .on_refresh(&link, 5, None, 1, 3 * REFRESH_NS, t0)
            .is_some());
        // Recentering increments reference_space_generation -> skip_revision.
        deliver(&link, 6, 5, None, t0);
        presenter.on_refresh(&link, 6, Some(shown(6)), 1, 4 * REFRESH_NS, t0);
        assert!(presenter
            .on_refresh(&link, 6, Some(shown(6)), 2, 5 * REFRESH_NS, t0)
            .is_none());
        assert_eq!(link.telemetry().skip_revision, 1);
        // Setting mode Off stops synthesis and stops counting skips.
        link.set_mode(snail_ssw::SswMode::Off);
        presenter.on_refresh(&link, 7, Some(shown(7)), 2, 6 * REFRESH_NS, t0);
        assert!(presenter
            .on_refresh(&link, 7, Some(shown(7)), 2, 7 * REFRESH_NS, t0)
            .is_none());
        assert_eq!(link.telemetry().skip_no_field, 0);
    }
}
