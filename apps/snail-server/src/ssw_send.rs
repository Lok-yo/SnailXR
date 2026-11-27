//! SSW motion-field sending (plan PR-6, RFC-0007): what the frame thread
//! does with each estimate, and how a field becomes `MotionFieldChunk`
//! datagrams. GPU work lives in `snail_gpu::GpuMotionEstimator`; this module
//! is plain logic so it is tested without a GPU.
//!
//! Per game frame N the frame host:
//! 1. asks [`SswChain::begin`] whether N continues the previous frame (same
//!    configuration revision and reference space, later render time); if
//!    not, the estimator is reset and N only primes it;
//! 2. submits N to the estimator between composition and encoding;
//! 3. after N's video is published, collects the estimate and turns it into a
//!    [`LiveMotionField`] with [`SswChain::complete`], which applies the
//!    RFC-0007 rules: source interval 1–100 ms, no field for keyframes, and
//!    the bitrate budget (encoding 1 → 32-px blocks → no field).

use snail_core::FrameId;
use snail_protocol::{
    MotionFieldChunk, MotionFieldEncoding, MotionFieldFlags, MAX_MOTION_SOURCE_INTERVAL_NS,
    MIN_MOTION_SOURCE_INTERVAL_NS, MOTION_CHUNK_BYTES, SSW_MOTION_BUDGET_DEFAULT_KBPS,
};
use snail_ssw::{budget_bytes_per_field, fit_to_budget, Estimate, MotionField, Quat};

/// Setting 15, SSW mode.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum SswMode {
    /// No estimation, no fields.
    Off,
    /// The game runs at full rate; fields cover late and lost frames (the
    /// default since the headset synthesizes, PR-8).
    #[default]
    Auto,
    /// Game at half rate, every other refresh synthesized (pacing: PR-9).
    LockedHalf,
    /// `auto` ↔ `locked_half` by load (PR-9).
    Adaptive,
}

impl SswMode {
    /// Option names in wire order (setting 15 values 0..=3).
    pub const OPTIONS: &'static [&'static str] = &["off", "auto", "locked-half", "adaptive"];

    pub const fn index(self) -> u8 {
        match self {
            Self::Off => 0,
            Self::Auto => 1,
            Self::LockedHalf => 2,
            Self::Adaptive => 3,
        }
    }

    pub const fn from_index(index: u8) -> Option<Self> {
        match index {
            0 => Some(Self::Off),
            1 => Some(Self::Auto),
            2 => Some(Self::LockedHalf),
            3 => Some(Self::Adaptive),
            _ => None,
        }
    }

    pub const fn name(self) -> &'static str {
        Self::OPTIONS[self.index() as usize]
    }

    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "off" => Some(Self::Off),
            "auto" | "on" => Some(Self::Auto),
            "locked-half" | "locked_half" | "half" => Some(Self::LockedHalf),
            "adaptive" => Some(Self::Adaptive),
            _ => None,
        }
    }

    /// Every mode but `off` estimates and sends fields. The game pacing of
    /// `locked-half` and `adaptive` arrives with PR-9; until then they send
    /// fields like `auto`.
    pub const fn sends_fields(self) -> bool {
        !matches!(self, Self::Off)
    }
}

/// Setting 16 bounds and default, in kbps.
pub const SSW_BUDGET_KBPS_MIN: u32 = 250;
pub const SSW_BUDGET_KBPS_MAX: u32 = 8_000;
pub const SSW_BUDGET_KBPS_STEP: u32 = 250;
pub const SSW_BUDGET_KBPS_DEFAULT: u32 = SSW_MOTION_BUDGET_DEFAULT_KBPS;

/// One frame as the estimator saw it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SswFrame {
    pub frame_id: FrameId,
    /// `render_pose_time` in headset nanoseconds.
    pub render_ns: u64,
    pub config_revision: u32,
    pub reference_space_generation: u32,
    /// N is an IDR: the headset never synthesizes from it. Known only
    /// after encoding, so [`SswChain::complete`] sets it.
    pub keyframe: bool,
    /// `render_pose` orientation (view → tracking).
    pub orientation: Quat,
}

/// A motion field ready for the network thread.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LiveMotionField {
    /// Alignment revision the frame was rendered under (as in
    /// `LiveEncodedFrame`); a revoked revision is never sent.
    pub spatial_revision: u64,
    pub frame_id: FrameId,
    pub prev_frame_id: FrameId,
    pub config_revision: u32,
    pub source_interval_ns: u32,
    pub eyes: u8,
    pub grid_w: u8,
    pub grid_h: u8,
    pub block_px: u8,
    pub quant: u8,
    pub flags: MotionFieldFlags,
    /// `encoding = 1` payload, at most 48 chunks.
    pub payload: Vec<u8>,
    /// Grid halvings applied to fit the budget.
    pub coarsened: u8,
}

impl LiveMotionField {
    /// Datagrams this field needs.
    pub fn chunk_count(&self) -> usize {
        self.payload.len().div_ceil(MOTION_CHUNK_BYTES)
    }

    /// Chunk `index` (`< chunk_count`): every chunk but the last carries
    /// exactly `MOTION_CHUNK_BYTES` (RFC-0007 §2.1).
    ///
    /// # Panics
    /// If `index` is out of range.
    pub fn chunk(&self, index: usize) -> MotionFieldChunk<'_> {
        let count = self.chunk_count();
        assert!(index < count, "chunk {index} of {count}");
        let start = index * MOTION_CHUNK_BYTES;
        let end = (start + MOTION_CHUNK_BYTES).min(self.payload.len());
        MotionFieldChunk {
            frame_id: self.frame_id,
            prev_frame_id: self.prev_frame_id,
            config_revision: self.config_revision,
            source_interval_ns: self.source_interval_ns,
            eyes: self.eyes,
            grid_w: self.grid_w,
            grid_h: self.grid_h,
            block_px: self.block_px,
            quant: self.quant,
            flags: self.flags,
            encoding: MotionFieldEncoding::DeltaZeroRun,
            chunk_index: index as u8,
            chunk_count: count as u8,
            payload_total: self.payload.len() as u16,
            payload: &self.payload[start..end],
        }
    }
}

/// Why an estimate produced no field.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SswSkip {
    /// The chain was reset: there is no previous frame.
    NoPrevious,
    /// Render times not 1–100 ms apart.
    Interval,
    /// N is a keyframe.
    Keyframe,
    /// Not even 32-px blocks fit the budget.
    OverBudget,
}

/// Counters of the frame thread, shown by `status`.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct SswSendStats {
    /// Estimates collected from the GPU.
    pub estimates: u64,
    /// Fields handed to the network thread.
    pub fields: u64,
    /// Fields sent with 32-px blocks to fit the budget.
    pub coarsened: u64,
    pub skipped_interval: u64,
    pub skipped_keyframe: u64,
    pub over_budget: u64,
    /// Fields flagged `SCENE_CUT`.
    pub scene_cuts: u64,
    /// Chain restarts (revision, reference space or time going backwards).
    pub resets: u64,
    /// Estimator creation or GPU failures.
    pub errors: u64,
    pub last_payload_bytes: u32,
    pub max_payload_bytes: u32,
    pub payload_bytes_total: u64,
    /// Estimator GPU time of the last estimate (`me_gpu_ms`).
    pub me_gpu_ns_last: u64,
    pub me_gpu_ns_max: u64,
    /// Submit → collect wall time of the last estimate.
    pub me_wall_ns_last: u64,
}

impl SswSendStats {
    /// Counts what [`SswChain::complete`] returned.
    pub fn record(&mut self, result: &Result<LiveMotionField, SswSkip>, scene_cut: bool) {
        self.estimates += 1;
        match result {
            Ok(field) => {
                let bytes = field.payload.len() as u32;
                self.fields += 1;
                self.coarsened += u64::from(field.coarsened > 0);
                self.scene_cuts += u64::from(scene_cut);
                self.last_payload_bytes = bytes;
                self.max_payload_bytes = self.max_payload_bytes.max(bytes);
                self.payload_bytes_total += u64::from(bytes);
            }
            Err(SswSkip::Interval) => self.skipped_interval += 1,
            Err(SswSkip::Keyframe) => self.skipped_keyframe += 1,
            Err(SswSkip::OverBudget) => self.over_budget += 1,
            Err(SswSkip::NoPrevious) => {}
        }
    }

    pub fn record_timing(&mut self, gpu_ns: Option<u64>, wall_ns: u64) {
        if let Some(ns) = gpu_ns {
            self.me_gpu_ns_last = ns;
            self.me_gpu_ns_max = self.me_gpu_ns_max.max(ns);
        }
        self.me_wall_ns_last = wall_ns;
    }
}

/// Network-thread counters of one headset session.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct SswSessionReport {
    /// The session negotiated `SSW_V1` on v0.8.
    pub negotiated: bool,
    /// Fields whose every chunk entered the socket.
    pub fields_sent: u64,
    pub chunks_sent: u64,
    /// Fields cut short by a full socket (the rest of their chunks dropped).
    pub fields_would_block: u64,
    /// Fields for another stream configuration revision, dropped.
    pub fields_stale: u64,
    /// Headset `SswTelemetry` datagrams received.
    pub telemetry_received: u64,
}

/// Which frames the estimator holds, and the temporal candidate.
#[derive(Clone, Debug, Default)]
pub struct SswChain {
    previous: Option<SswFrame>,
    current: Option<SswFrame>,
    temporal: Option<MotionField>,
}

impl SswChain {
    /// Registers `frame` as the next one pushed to the estimator. Returns
    /// `true` when the estimator must be reset first: no frame yet, or
    /// another configuration revision or reference space, or a render time
    /// that does not move forward.
    pub fn begin(&mut self, frame: SswFrame) -> bool {
        let continues = self.current.is_some_and(|last| {
            last.config_revision == frame.config_revision
                && last.reference_space_generation == frame.reference_space_generation
                && frame.render_ns > last.render_ns
                && frame.frame_id > last.frame_id
        });
        if continues {
            self.previous = self.current;
        } else {
            self.previous = None;
            self.temporal = None;
        }
        self.current = Some(frame);
        !continues
    }

    /// Forgets everything (stream reconfigured, SSW switched off, idle).
    pub fn clear(&mut self) {
        *self = Self::default();
    }

    /// The previous field, the estimator's temporal candidate.
    pub fn temporal(&self) -> Option<&MotionField> {
        self.temporal.as_ref()
    }

    /// Turns the estimate of the frame given to the last [`Self::begin`]
    /// into a field for the wire.
    pub fn complete(
        &mut self,
        estimate: &Estimate,
        keyframe: bool,
        budget_kbps: u32,
        spatial_revision: u64,
    ) -> Result<LiveMotionField, SswSkip> {
        let (Some(previous), Some(current)) = (self.previous, self.current) else {
            return Err(SswSkip::NoPrevious);
        };
        let current = SswFrame {
            keyframe,
            ..current
        };
        // A cut's field is no prediction for the next frame.
        self.temporal = (!estimate.scene_cut).then(|| estimate.field.clone());
        build_field(&previous, &current, estimate, budget_kbps, spatial_revision)
    }
}

/// RFC-0007 rules for one field (see the module docs).
pub fn build_field(
    previous: &SswFrame,
    current: &SswFrame,
    estimate: &Estimate,
    budget_kbps: u32,
    spatial_revision: u64,
) -> Result<LiveMotionField, SswSkip> {
    let interval = current
        .render_ns
        .checked_sub(previous.render_ns)
        .and_then(|ns| u32::try_from(ns).ok())
        .filter(|ns| (MIN_MOTION_SOURCE_INTERVAL_NS..=MAX_MOTION_SOURCE_INTERVAL_NS).contains(ns))
        .ok_or(SswSkip::Interval)?;
    if current.keyframe {
        return Err(SswSkip::Keyframe);
    }
    let budget = budget_bytes_per_field(budget_kbps, interval);
    let fitted = fit_to_budget(&estimate.field, budget).ok_or(SswSkip::OverBudget)?;
    let shape = fitted.field.shape();
    let mut flags = MotionFieldFlags::HEAD_COMPENSATED;
    if estimate.scene_cut {
        flags = flags.union(MotionFieldFlags::SCENE_CUT);
    }
    Ok(LiveMotionField {
        spatial_revision,
        frame_id: current.frame_id,
        prev_frame_id: previous.frame_id,
        config_revision: current.config_revision,
        source_interval_ns: interval,
        eyes: shape.eyes(),
        grid_w: shape.grid_w(),
        grid_h: shape.grid_h(),
        block_px: shape.block_px(),
        quant: shape.quant(),
        flags,
        payload: fitted.payload,
        coarsened: fitted.coarsened,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use snail_ssw::{decode_payload, Encoding, FieldShape};

    const MS: u64 = 1_000_000;

    fn frame(id: u64, render_ms: u64) -> SswFrame {
        SswFrame {
            frame_id: FrameId::new(id),
            render_ns: 5_000 * MS + render_ms * MS,
            config_revision: 1,
            reference_space_generation: 1,
            keyframe: false,
            orientation: Quat::IDENTITY,
        }
    }

    /// A field whose payload does not compress: pseudo-random vectors.
    fn estimate(grid: (u8, u8), scene_cut: bool) -> Estimate {
        let shape = FieldShape::new(2, grid.0, grid.1, 16, 2).unwrap();
        let mut field = MotionField::zeroed(shape);
        let mut x = 12_345u32;
        for eye in 0..2 {
            for by in 0..usize::from(grid.1) {
                for bx in 0..usize::from(grid.0) {
                    x = x.wrapping_mul(1_103_515_245).wrapping_add(12_345);
                    let v = [((x >> 16) % 61) as i8 - 30, ((x >> 8) % 61) as i8 - 30];
                    field.set(eye, bx, by, v, 3);
                }
            }
        }
        Estimate {
            field,
            scene_cut,
            mean_residual: 1.0,
            mean_texture: 10.0,
        }
    }

    #[test]
    fn modes_round_trip_and_only_off_is_silent() {
        for (i, name) in SswMode::OPTIONS.iter().enumerate() {
            let mode = SswMode::from_index(i as u8).unwrap();
            assert_eq!((mode.index(), mode.name()), (i as u8, *name));
            assert_eq!(SswMode::parse(name), Some(mode));
            assert_eq!(mode.sends_fields(), i != 0);
        }
        assert_eq!(SswMode::from_index(4), None);
        assert_eq!(SswMode::default(), SswMode::Auto);
    }

    #[test]
    fn chain_resets_on_revision_generation_and_time() {
        let mut chain = SswChain::default();
        assert!(chain.begin(frame(1, 0)), "first frame only primes");
        assert_eq!(
            chain.complete(&estimate((4, 3), false), false, 2_000, 1),
            Err(SswSkip::NoPrevious)
        );
        assert!(!chain.begin(frame(2, 11)));
        let field = chain
            .complete(&estimate((4, 3), false), false, 2_000, 1)
            .unwrap();
        assert_eq!((field.prev_frame_id.get(), field.frame_id.get()), (1, 2));
        assert_eq!(field.source_interval_ns, 11_000_000);
        assert!(chain.temporal().is_some());
        let new_revision = SswFrame {
            config_revision: 2,
            ..frame(3, 22)
        };
        assert!(chain.begin(new_revision));
        assert!(chain.temporal().is_none());
        let new_space = SswFrame {
            reference_space_generation: 2,
            ..new_revision
        };
        assert!(chain.begin(SswFrame {
            frame_id: FrameId::new(4),
            render_ns: new_space.render_ns + 11 * MS,
            ..new_space
        }));
        assert!(chain.begin(frame(5, 0)), "render time went backwards");
        // A cut's field is not kept as the temporal candidate.
        assert!(!chain.begin(frame(6, 11)));
        chain
            .complete(&estimate((4, 3), true), false, 2_000, 1)
            .unwrap();
        assert!(chain.temporal().is_none());
    }

    #[test]
    fn rfc_rules_interval_keyframe_and_budget() {
        let small = estimate((8, 6), false);
        let ok = build_field(&frame(1, 0), &frame(2, 11), &small, 2_000, 7).unwrap();
        assert_eq!(ok.flags, MotionFieldFlags::HEAD_COMPENSATED);
        assert_eq!((ok.block_px, ok.grid_w, ok.coarsened), (16, 8, 0));
        assert_eq!(ok.spatial_revision, 7);
        assert_eq!(
            build_field(&frame(1, 0), &frame(2, 0), &small, 2_000, 1),
            Err(SswSkip::Interval)
        );
        assert_eq!(
            build_field(&frame(1, 0), &frame(2, 101), &small, 2_000, 1),
            Err(SswSkip::Interval)
        );
        let key = SswFrame {
            keyframe: true,
            ..frame(2, 11)
        };
        assert_eq!(
            build_field(&frame(1, 0), &key, &small, 2_000, 1),
            Err(SswSkip::Keyframe)
        );
        let cut = build_field(
            &frame(1, 0),
            &frame(2, 11),
            &estimate((8, 6), true),
            2_000,
            1,
        )
        .unwrap();
        assert!(cut.flags.contains(MotionFieldFlags::SCENE_CUT));
        // 100×112 incompressible blocks: ~45 KB. 2 Mbps at 11 ms allows
        // ~2.7 KB, so it coarsens or gives up; 8 Mbps at 100 ms allows 100 KB.
        let big = estimate((100, 112), false);
        assert_eq!(
            build_field(&frame(1, 0), &frame(2, 11), &big, 2_000, 1),
            Err(SswSkip::OverBudget)
        );
        let roomy = build_field(&frame(1, 0), &frame(2, 100), &big, 8_000, 1).unwrap();
        assert_eq!(roomy.coarsened, 0);
        let budget = budget_bytes_per_field(8_000, 25_000_000);
        let squeezed = build_field(&frame(1, 0), &frame(2, 25), &big, 8_000, 1).unwrap();
        assert_eq!((squeezed.coarsened, squeezed.block_px), (1, 32));
        assert!(squeezed.payload.len() <= budget);
    }

    #[test]
    fn chunks_reassemble_into_the_payload() {
        let field = build_field(
            &frame(1, 0),
            &frame(2, 100),
            &estimate((100, 112), false),
            8_000,
            1,
        )
        .unwrap();
        let count = field.chunk_count();
        assert!(count > 1 && count <= 48, "{count}");
        let mut joined = Vec::new();
        let first = field.chunk(0);
        for i in 0..count {
            let chunk = field.chunk(i);
            assert!(chunk.same_field_as(&first));
            assert_eq!(usize::from(chunk.chunk_index), i);
            assert_eq!(chunk.payload_offset(), joined.len());
            if i + 1 < count {
                assert_eq!(chunk.payload.len(), MOTION_CHUNK_BYTES);
            }
            joined.extend_from_slice(chunk.payload);
        }
        assert_eq!(joined, field.payload);
        assert_eq!(usize::from(first.payload_total), joined.len());
        let shape =
            FieldShape::new(2, field.grid_w, field.grid_h, field.block_px, field.quant).unwrap();
        assert!(decode_payload(shape, Encoding::DeltaZeroRun, &joined).is_ok());
    }

    #[test]
    fn stats_count_each_outcome() {
        let mut stats = SswSendStats::default();
        let field = build_field(
            &frame(1, 0),
            &frame(2, 11),
            &estimate((8, 6), false),
            2_000,
            1,
        );
        stats.record(&field, true);
        stats.record(&Err(SswSkip::OverBudget), false);
        stats.record(&Err(SswSkip::Interval), false);
        stats.record_timing(Some(700_000), 2_000_000);
        stats.record_timing(None, 1_000_000);
        assert_eq!((stats.estimates, stats.fields, stats.scene_cuts), (3, 1, 1));
        assert_eq!((stats.over_budget, stats.skipped_interval), (1, 1));
        assert_eq!(stats.max_payload_bytes, field.unwrap().payload.len() as u32);
        assert_eq!(
            (stats.me_gpu_ns_last, stats.me_wall_ns_last),
            (700_000, 1_000_000)
        );
    }
}
