//! SpaceWarp v0.8 (`MotionFieldChunk` assembly, `snail_ssw::decide`, and `SswTelemetry`).

use std::collections::BTreeMap;

use snail_core::{FrameId, TimestampNs};
use snail_protocol::{MotionFieldChunk, MotionFieldEncoding, MotionFieldFlags, SswTelemetry};
use snail_ssw::{
    decide, decode_payload, Decision, Encoding, FieldInfo, FieldShape, MotionField, PresentedFrame,
    RefreshContext, SkipReason, SswCounters, SswMode, MAX_FIELD_PAYLOAD,
};

const MAX_INFLIGHT_FIELDS: usize = 4;

/// Decoded motion field held for display refresh simulation.
#[derive(Clone, Debug)]
pub struct DecodedMotionField {
    pub frame_id: FrameId,
    pub prev_frame_id: FrameId,
    pub config_revision: u32,
    pub source_interval_ns: u32,
    pub scene_cut: bool,
    pub shape: FieldShape,
    pub encoding: Encoding,
    pub field: MotionField,
    pub received_at_ns: TimestampNs,
    pub decode_duration_ns: u64,
}

#[derive(Clone, Debug)]
struct InflightField {
    prev_frame_id: FrameId,
    config_revision: u32,
    source_interval_ns: u32,
    scene_cut: bool,
    shape: FieldShape,
    encoding: MotionFieldEncoding,
    chunk_count: u8,
    payload_total: u16,
    chunks: Vec<Option<Vec<u8>>>,
    received_count: u8,
    total_bytes: usize,
}

/// Summary counters for SSW motion-field ingestion and vsync decision outcomes.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct SswSummary {
    pub chunks_received: u64,
    pub chunks_rejected: u64,
    pub fields_decoded: u64,
    pub decode_errors: u64,
    pub synth_frames: u64,
    pub real_frames: u64,
    pub skip_no_field: u64,
    pub skip_scene_cut: u64,
    pub skip_revision: u64,
    pub skip_ratio: u64,
    pub skip_prev_mismatch: u64,
    pub late_field: u64,
    pub telemetry_reports_sent: u64,
}

/// Assembles [`MotionFieldChunk`] UDP packets into [`DecodedMotionField`].
#[derive(Debug, Default)]
pub struct MotionFieldAssembler {
    inflight: BTreeMap<u64, InflightField>,
    pub chunks_received: u64,
    pub chunks_rejected: u64,
    pub fields_decoded: u64,
    pub decode_errors: u64,
    highest_completed_id: Option<u64>,
}

impl MotionFieldAssembler {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push_chunk(
        &mut self,
        chunk: &MotionFieldChunk<'_>,
        now_ns: TimestampNs,
        decode_started_ns: TimestampNs,
    ) -> Option<DecodedMotionField> {
        self.chunks_received = self.chunks_received.saturating_add(1);
        if chunk.chunk_count == 0 || chunk.chunk_index >= chunk.chunk_count {
            self.chunks_rejected = self.chunks_rejected.saturating_add(1);
            return None;
        }
        let Ok(shape) = FieldShape::new(
            chunk.eyes,
            chunk.grid_w,
            chunk.grid_h,
            chunk.block_px,
            chunk.quant,
        ) else {
            self.chunks_rejected = self.chunks_rejected.saturating_add(1);
            return None;
        };

        let fid = chunk.frame_id.get();
        if self.highest_completed_id.is_some_and(|done| fid <= done) {
            return None;
        }

        if !self.inflight.contains_key(&fid) {
            while self.inflight.len() >= MAX_INFLIGHT_FIELDS {
                if let Some((&oldest, _)) = self.inflight.first_key_value() {
                    self.inflight.remove(&oldest);
                } else {
                    break;
                }
            }
            self.inflight.insert(
                fid,
                InflightField {
                    prev_frame_id: chunk.prev_frame_id,
                    config_revision: chunk.config_revision,
                    source_interval_ns: chunk.source_interval_ns,
                    scene_cut: chunk.flags.contains(MotionFieldFlags::SCENE_CUT),
                    shape,
                    encoding: chunk.encoding,
                    chunk_count: chunk.chunk_count,
                    payload_total: chunk.payload_total,
                    chunks: vec![None; usize::from(chunk.chunk_count)],
                    received_count: 0,
                    total_bytes: 0,
                },
            );
        }

        let state = self.inflight.get_mut(&fid)?;
        if state.prev_frame_id != chunk.prev_frame_id
            || state.config_revision != chunk.config_revision
            || state.source_interval_ns != chunk.source_interval_ns
            || state.shape != shape
            || state.encoding != chunk.encoding
            || state.chunk_count != chunk.chunk_count
            || state.payload_total != chunk.payload_total
        {
            self.chunks_rejected = self.chunks_rejected.saturating_add(1);
            return None;
        }
        if chunk.flags.contains(MotionFieldFlags::SCENE_CUT) {
            state.scene_cut = true;
        }

        let idx = usize::from(chunk.chunk_index);
        if state.chunks[idx].is_some() {
            return None;
        }
        if state.total_bytes.saturating_add(chunk.payload.len()) > MAX_FIELD_PAYLOAD {
            self.chunks_rejected = self.chunks_rejected.saturating_add(1);
            self.inflight.remove(&fid);
            return None;
        }

        state.total_bytes += chunk.payload.len();
        state.chunks[idx] = Some(chunk.payload.to_vec());
        state.received_count = state.received_count.saturating_add(1);
        if state.received_count < state.chunk_count {
            return None;
        }

        let done = self.inflight.remove(&fid)?;
        self.highest_completed_id = Some(fid);

        let mut payload = Vec::with_capacity(done.total_bytes);
        for c in done.chunks.into_iter().flatten() {
            payload.extend_from_slice(&c);
        }

        let encoding = to_ssw_encoding(done.encoding);
        match decode_payload(done.shape, encoding, &payload) {
            Ok(field) => {
                self.fields_decoded = self.fields_decoded.saturating_add(1);
                Some(DecodedMotionField {
                    frame_id: chunk.frame_id,
                    prev_frame_id: done.prev_frame_id,
                    config_revision: done.config_revision,
                    source_interval_ns: done.source_interval_ns,
                    scene_cut: done.scene_cut,
                    shape: done.shape,
                    encoding,
                    field,
                    received_at_ns: now_ns,
                    decode_duration_ns: now_ns
                        .as_nanos()
                        .saturating_sub(decode_started_ns.as_nanos()),
                })
            }
            Err(_) => {
                self.decode_errors = self.decode_errors.saturating_add(1);
                None
            }
        }
    }
}

fn to_ssw_encoding(enc: MotionFieldEncoding) -> Encoding {
    match enc {
        MotionFieldEncoding::Raw => Encoding::Raw,
        MotionFieldEncoding::DeltaZeroRun => Encoding::DeltaZeroRun,
    }
}

/// Simulates headset SSW vsync presentation using [`snail_ssw::decide`] and produces [`SswTelemetry`].
#[derive(Debug)]
pub struct SswSimState {
    pub mode: SswMode,
    pub enabled: bool,
    pub assembler: MotionFieldAssembler,
    counters: SswCounters,
    latest_field: Option<DecodedMotionField>,
    presented: Option<PresentedFrame>,
    latest_real_frame: Option<(FrameId, TimestampNs, bool, u32, u32)>,
    last_presented_frame_id: Option<FrameId>,
    telemetry_sent: u64,
}

impl Default for SswSimState {
    fn default() -> Self {
        Self::new(SswMode::Auto)
    }
}

impl SswSimState {
    pub fn new(mode: SswMode) -> Self {
        Self {
            mode,
            enabled: mode != SswMode::Off,
            assembler: MotionFieldAssembler::new(),
            counters: SswCounters::default(),
            latest_field: None,
            presented: None,
            latest_real_frame: None,
            last_presented_frame_id: None,
            telemetry_sent: 0,
        }
    }

    pub fn on_motion_chunk(&mut self, chunk: &MotionFieldChunk<'_>, now_ns: TimestampNs) {
        let before_rej = self.assembler.chunks_rejected;
        let decoded = self.assembler.push_chunk(chunk, now_ns, now_ns);
        if self.assembler.chunks_rejected > before_rej {
            self.counters.note_chunk_rejected();
        }
        if let Some(field) = decoded {
            self.latest_field = Some(field);
        }
    }

    pub fn on_completed_video_frame(
        &mut self,
        frame_id: FrameId,
        completed_at_ns: TimestampNs,
        is_keyframe: bool,
        revision: u32,
        reference_space_generation: u32,
    ) {
        self.latest_real_frame = Some((
            frame_id,
            completed_at_ns,
            is_keyframe,
            revision,
            reference_space_generation,
        ));
        if self.enabled {
            let matching_field = self
                .latest_field
                .as_ref()
                .is_some_and(|f| f.frame_id == frame_id);
            if !matching_field {
                self.counters.note_late_field();
            }
        }
    }

    /// Run one simulated display refresh tick and return the [`Decision`].
    pub fn tick_vsync(
        &mut self,
        revision: u32,
        reference_space_generation: u32,
        predicted_display_time_ns: u64,
    ) -> Decision {
        let (new_real_frame_ready, latest_fid, completed_ns, is_keyframe, latest_rev, latest_gen) =
            match self.latest_real_frame {
                Some((fid, ts, kf, rev, gen)) => (
                    self.last_presented_frame_id != Some(fid),
                    fid,
                    ts,
                    kf,
                    rev,
                    gen,
                ),
                None => return Decision::Repeat(SkipReason::NothingPresented),
            };

        let field = self.latest_field.as_ref().map(|f| FieldInfo {
            frame_id: f.frame_id.get(),
            prev_frame_id: f.prev_frame_id.get(),
            config_revision: f.config_revision,
            scene_cut: f.scene_cut,
            source_interval_ns: f.source_interval_ns,
        });

        let ctx = RefreshContext {
            mode: if self.enabled {
                self.mode
            } else {
                SswMode::Off
            },
            new_real_frame_ready,
            presented: self.presented,
            field,
            current_config_revision: revision,
            current_reference_space_generation: reference_space_generation,
            predicted_display_time_ns,
        };
        let decision = decide(&ctx);
        self.counters.record(decision);

        if matches!(decision, Decision::PresentReal) {
            let prev_id = self.last_presented_frame_id.map(FrameId::get);
            self.last_presented_frame_id = Some(latest_fid);
            self.presented = Some(PresentedFrame {
                frame_id: latest_fid.get(),
                previous_real_frame_id: prev_id,
                render_pose_time_ns: completed_ns.as_nanos(),
                config_revision: latest_rev,
                reference_space_generation: latest_gen,
                keyframe: is_keyframe,
                config_changed: false,
            });
        }

        decision
    }

    pub fn build_telemetry(&mut self) -> SswTelemetry {
        self.telemetry_sent = self.telemetry_sent.saturating_add(1);
        SswTelemetry {
            synth_frames: self.counters.synth_frames,
            real_frames: self.counters.real_frames,
            skip_no_field: self.counters.skip_no_field,
            skip_scene_cut: self.counters.skip_scene_cut,
            skip_revision: self.counters.skip_revision,
            skip_ratio: self.counters.skip_ratio,
            skip_prev_mismatch: self.counters.skip_prev_mismatch,
            late_field: self.counters.late_field,
            chunks_rejected: self.counters.chunks_rejected,
            warp_gpu_us_p50: 420,
            warp_gpu_us_p95: 780,
            field_lead_us_p50: 1_800,
        }
    }

    pub fn summary(&self) -> SswSummary {
        SswSummary {
            chunks_received: self.assembler.chunks_received,
            chunks_rejected: self.assembler.chunks_rejected,
            fields_decoded: self.assembler.fields_decoded,
            decode_errors: self.assembler.decode_errors,
            synth_frames: u64::from(self.counters.synth_frames),
            real_frames: u64::from(self.counters.real_frames),
            skip_no_field: u64::from(self.counters.skip_no_field),
            skip_scene_cut: u64::from(self.counters.skip_scene_cut),
            skip_revision: u64::from(self.counters.skip_revision),
            skip_ratio: u64::from(self.counters.skip_ratio),
            skip_prev_mismatch: u64::from(self.counters.skip_prev_mismatch),
            late_field: u64::from(self.counters.late_field),
            telemetry_reports_sent: self.telemetry_sent,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use snail_core::ClockDomain;
    use snail_protocol::MOTION_CHUNK_BYTES;
    use snail_ssw::encode_payload;

    #[test]
    fn reassembles_chunked_motion_field_and_decodes() {
        let shape = FieldShape::new(2, 8, 6, 16, 2).unwrap();
        let mut field = MotionField::zeroed(shape);
        field.set(0, 1, 2, [1, -2], 3);
        field.set(1, 3, 4, [-1, 2], 3);
        let encoded = encode_payload(&field, Encoding::DeltaZeroRun);
        assert!(!encoded.is_empty());

        let chunk_size = MOTION_CHUNK_BYTES.min(8);
        let chunks: Vec<&[u8]> = encoded.chunks(chunk_size).collect();
        let mut sim = SswSimState::new(SswMode::Auto);

        // Present frame 41 (keyframe) then frame 42 (non-keyframe) with decoded field for 42.
        sim.on_completed_video_frame(
            FrameId::new(41),
            TimestampNs::new(ClockDomain::Headset, 10_000),
            true,
            1,
            1,
        );
        assert_eq!(sim.tick_vsync(1, 1, 10_000), Decision::PresentReal);

        for (idx, part) in chunks.iter().enumerate() {
            let chunk = MotionFieldChunk {
                frame_id: FrameId::new(42),
                prev_frame_id: FrameId::new(41),
                config_revision: 1,
                source_interval_ns: 22_222_222,
                eyes: shape.eyes(),
                grid_w: shape.grid_w(),
                grid_h: shape.grid_h(),
                block_px: shape.block_px(),
                quant: shape.quant(),
                flags: MotionFieldFlags::HEAD_COMPENSATED,
                encoding: MotionFieldEncoding::DeltaZeroRun,
                chunk_index: idx as u8,
                chunk_count: chunks.len() as u8,
                payload_total: encoded.len() as u16,
                payload: part,
            };
            sim.on_motion_chunk(
                &chunk,
                TimestampNs::new(ClockDomain::Headset, 20_000 + idx as u64 * 100),
            );
        }

        assert_eq!(sim.summary().fields_decoded, 1);
        sim.on_completed_video_frame(
            FrameId::new(42),
            TimestampNs::new(ClockDomain::Headset, 1_000_000),
            false,
            1,
            1,
        );
        assert_eq!(sim.tick_vsync(1, 1, 1_000_000), Decision::PresentReal);
        assert!(matches!(
            sim.tick_vsync(1, 1, 1_000_000 + 11_111_111),
            Decision::Synthesize { .. }
        ));
        // Recenter bumps reference_space_generation -> SSW must not synthesize across generations.
        assert_eq!(
            sim.tick_vsync(1, 2, 1_000_000 + 15_000_000),
            Decision::Repeat(SkipReason::ReferenceSpace)
        );
        let tel = sim.build_telemetry();
        assert_eq!(tel.real_frames, 2);
        assert_eq!(tel.synth_frames, 1);
    }
}
