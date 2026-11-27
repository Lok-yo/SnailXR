//! Bounded encoded-video handoff. No native runtime or GPU object crosses here.

use std::sync::{
    atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, Ordering},
    Arc, Condvar, Mutex,
};
use std::time::Duration;

use crate::metrics::{FixedNsSamples, NsSummary};
use snail_codec::VideoCodec;
use snail_core::{ClockDomain, DurationNs, FrameId, SessionId, TimestampNs};
use snail_protocol::{FrameFlags, FrameMetadata, SswTelemetry};

use crate::ssw_send::{LiveMotionField, SswMode, SSW_BUDGET_KBPS_DEFAULT};
use snail_runtime::{CalibrationPolicy, RuntimeTracking};

/// Bounded access-unit size ceiling admitted by the live PCVR video mailbox and UDP sender.
pub(crate) const MAX_LIVE_FRAME_BYTES: usize = 1_024 * 1_024;

/// Pixels and the exact raw tracking sample used to render them, not the latest
/// tracking sample at encoder completion. Carries IDR or single-reference P access units.
#[derive(Debug)]
pub struct LiveEncodedFrame {
    /// Local-only explicit alignment revision used to render; never a wire
    /// replacement for source reference-space generation or clock revision.
    pub spatial_revision: u64,
    pub codec: VideoCodec,
    pub metadata: FrameMetadata,
    pub render_tracking: RuntimeTracking,
    pub bytes: Vec<u8>,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct LiveMailboxReport {
    pub published: u64,
    pub replaced: u64,
    pub busy_drops: u64,
}

#[derive(Default)]
struct Inner {
    latest: Mutex<Option<LiveEncodedFrame>>,
    notify: Condvar,
    stopped: AtomicBool,
    force_idr: AtomicBool,
    published: AtomicU64,
    replaced: AtomicU64,
    busy_drops: AtomicU64,
    active_spatial_revision: AtomicU64,
    last_spatial_revision: AtomicU64,
    ssw: SswShared,
}

/// SSW state shared by the frame thread, the network thread and the
/// console: the settings, whether the current headset negotiated `SSW_V1`,
/// its latest counters, and one latest-value slot of motion fields.
struct SswShared {
    mode: AtomicU8,
    budget_kbps: AtomicU32,
    peer: AtomicBool,
    motion: Mutex<Option<LiveMotionField>>,
    telemetry: Mutex<Option<SswTelemetry>>,
    published: AtomicU64,
    replaced: AtomicU64,
}

impl Default for SswShared {
    fn default() -> Self {
        Self {
            mode: AtomicU8::new(SswMode::Off.index()),
            budget_kbps: AtomicU32::new(SSW_BUDGET_KBPS_DEFAULT),
            peer: AtomicBool::new(false),
            motion: Mutex::new(None),
            telemetry: Mutex::new(None),
            published: AtomicU64::new(0),
            replaced: AtomicU64::new(0),
        }
    }
}

/// One encoded latest-value slot; lock contention drops instead of waiting.
#[derive(Clone, Default)]
pub struct LiveVideoMailbox(Arc<Inner>);

impl LiveVideoMailbox {
    /// Single composition-control owner activates only a newly accepted
    /// explicit correspondence. Revocation does not permit an old revision.
    pub fn activate_spatial_revision(&self, revision: u64) -> bool {
        if self.is_stopped()
            || revision == 0
            || self
                .0
                .last_spatial_revision
                .fetch_update(Ordering::AcqRel, Ordering::Acquire, |last| {
                    (revision > last).then_some(revision)
                })
                .is_err()
        {
            return false;
        }
        self.0
            .active_spatial_revision
            .store(revision, Ordering::Release);
        true
    }

    pub fn revoke_spatial_revision(&self) {
        self.0.active_spatial_revision.store(0, Ordering::Release);
    }

    pub(crate) fn can_send(&self, frame: &LiveEncodedFrame) -> bool {
        self.is_spatial_revision_active(frame.spatial_revision)
    }

    pub fn is_spatial_revision_active(&self, revision: u64) -> bool {
        !self.is_stopped()
            && revision != 0
            && self.0.active_spatial_revision.load(Ordering::Acquire) == revision
    }

    pub fn active_spatial_revision(&self) -> u64 {
        if self.is_stopped() {
            0
        } else {
            self.0.active_spatial_revision.load(Ordering::Acquire)
        }
    }

    /// Requests the live encoder to emit an IDR frame at the next encode opportunity.
    pub fn request_idr(&self) {
        self.0.force_idr.store(true, Ordering::Release);
    }

    /// Consumes a pending IDR request if set.
    pub fn take_idr_request(&self) -> bool {
        self.0.force_idr.swap(false, Ordering::AcqRel)
    }

    pub fn try_publish(&self, frame: LiveEncodedFrame) -> bool {
        if !self.can_send(&frame)
            || frame.bytes.is_empty()
            || frame.bytes.len() > MAX_LIVE_FRAME_BYTES
        {
            return false;
        }
        // Contention drops are kept non-blocking (stop() must never wait on
        // a publisher), but a dropped P-frame breaks the decoder reference
        // chain. Request an IDR now instead of waiting one RTT for the
        // headset to notice the frame-ID gap and ask over TCP.
        let Ok(mut latest) = self.0.latest.try_lock() else {
            self.0.busy_drops.fetch_add(1, Ordering::Relaxed);
            if !frame.metadata.flags.contains(FrameFlags::KEYFRAME) {
                self.request_idr();
            }
            return false;
        };
        if !self.can_send(&frame) {
            return false;
        }
        let is_keyframe = frame.metadata.flags.contains(FrameFlags::KEYFRAME);
        let replaced_prev = latest.replace(frame).is_some();
        drop(latest);
        if replaced_prev {
            self.0.replaced.fetch_add(1, Ordering::Relaxed);
            if !is_keyframe {
                self.request_idr();
            }
        }
        self.0.published.fetch_add(1, Ordering::Relaxed);
        self.0.notify.notify_one();
        true
    }

    pub fn try_take(&self) -> Option<LiveEncodedFrame> {
        let mut latest = self.0.latest.try_lock().ok()?;
        let frame = latest.take();
        drop(latest);
        frame.filter(|frame| self.can_send(frame))
    }

    /// Waits up to `timeout` for a published frame (or immediate return on stop), then takes it.
    pub fn wait_for_publish(&self, timeout: Duration) -> Option<LiveEncodedFrame> {
        let mut guard = self.0.latest.lock().ok()?;
        if guard.is_none() && !self.is_stopped() && !timeout.is_zero() {
            let (next_guard, _) = self
                .0
                .notify
                .wait_timeout_while(guard, timeout, |slot| slot.is_none() && !self.is_stopped())
                .ok()?;
            guard = next_guard;
        }
        let frame = guard.take();
        drop(guard);
        frame.filter(|frame| self.can_send(frame))
    }

    /// Interrupts even if the value lock is contended. A stopped mailbox cannot
    /// be reused for a later process run or silently restart an old source.
    pub fn stop(&self) {
        self.0.stopped.store(true, Ordering::Release);
        if let Ok(mut latest) = self.0.latest.try_lock() {
            *latest = None;
        }
        self.0.notify.notify_all();
    }

    pub fn is_stopped(&self) -> bool {
        self.0.stopped.load(Ordering::Acquire)
    }

    /// Setting 15, read by the frame thread before every frame.
    pub fn set_ssw_mode(&self, mode: SswMode) {
        self.0.ssw.mode.store(mode.index(), Ordering::Release);
    }

    pub fn ssw_mode(&self) -> SswMode {
        SswMode::from_index(self.0.ssw.mode.load(Ordering::Acquire)).unwrap_or_default()
    }

    /// Setting 16, in kbps.
    pub fn set_ssw_budget_kbps(&self, kbps: u32) {
        self.0.ssw.budget_kbps.store(kbps, Ordering::Release);
    }

    pub fn ssw_budget_kbps(&self) -> u32 {
        self.0.ssw.budget_kbps.load(Ordering::Acquire)
    }

    /// Set by the network thread for each session: `SSW_V1` negotiated on a
    /// v0.8 session. Cleared when the session ends.
    pub fn set_ssw_peer(&self, negotiated: bool) {
        self.0.ssw.peer.store(negotiated, Ordering::Release);
        if !negotiated {
            if let Ok(mut slot) = self.0.ssw.motion.lock() {
                *slot = None;
            }
            if let Ok(mut slot) = self.0.ssw.telemetry.lock() {
                *slot = None;
            }
        }
    }

    /// Whether the frame thread should estimate: a mode that sends fields
    /// and a headset that can use them.
    pub fn ssw_active(&self) -> bool {
        !self.is_stopped()
            && self.0.ssw.peer.load(Ordering::Acquire)
            && self.ssw_mode().sends_fields()
    }

    /// Hands a field to the network thread, replacing an unsent older one.
    pub fn try_publish_motion(&self, field: LiveMotionField) -> bool {
        if !self.ssw_active() || !self.is_spatial_revision_active(field.spatial_revision) {
            return false;
        }
        let Ok(mut slot) = self.0.ssw.motion.try_lock() else {
            return false;
        };
        if slot.replace(field).is_some() {
            self.0.ssw.replaced.fetch_add(1, Ordering::Relaxed);
        }
        self.0.ssw.published.fetch_add(1, Ordering::Relaxed);
        true
    }

    pub fn try_take_motion(&self) -> Option<LiveMotionField> {
        let field = self.0.ssw.motion.try_lock().ok()?.take()?;
        self.is_spatial_revision_active(field.spatial_revision)
            .then_some(field)
    }

    /// Latest `SswTelemetry` of the headset (network thread → console).
    pub fn set_ssw_telemetry(&self, telemetry: SswTelemetry) {
        if let Ok(mut slot) = self.0.ssw.telemetry.lock() {
            *slot = Some(telemetry);
        }
    }

    pub fn ssw_telemetry(&self) -> Option<SswTelemetry> {
        self.0.ssw.telemetry.lock().ok().and_then(|slot| *slot)
    }

    /// Fields published by the frame thread and replaced before sending.
    pub fn ssw_mailbox_counts(&self) -> (u64, u64) {
        (
            self.0.ssw.published.load(Ordering::Relaxed),
            self.0.ssw.replaced.load(Ordering::Relaxed),
        )
    }

    pub fn report(&self) -> LiveMailboxReport {
        LiveMailboxReport {
            published: self.0.published.load(Ordering::Relaxed),
            replaced: self.0.replaced.load(Ordering::Relaxed),
            busy_drops: self.0.busy_drops.load(Ordering::Relaxed),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct LiveVideoReport {
    pub invalid_drops: u64,
    pub source_changed_drops: u64,
    pub late_drops: u64,
    pub expired_packets: u64,
    pub revoked_packets: u64,
    /// Bounded recent-window diagnostics over encoded frames offered for
    /// admission, including late drops. Negative lead/budget stays negative.
    pub source_age_at_admission: Option<NsSummary>,
    pub target_lead_at_admission: Option<NsSummary>,
    pub conservative_budget_at_admission: Option<NsSummary>,
}

#[derive(Default)]
pub(crate) struct LiveAdmissionTimings {
    source_age: FixedNsSamples,
    target_lead: FixedNsSamples,
    conservative_budget: FixedNsSamples,
}

impl LiveAdmissionTimings {
    pub(crate) fn observe(&mut self, frame: &LiveEncodedFrame, now: TimestampNs, reserve_ms: u64) {
        let tracking = frame.render_tracking;
        if now.domain() != ClockDomain::Pc
            || frame.metadata.source_time.domain() != ClockDomain::Pc
            || tracking.target_display_time_pc.domain() != ClockDomain::Pc
        {
            return;
        }
        let age = i128::from(now.as_nanos()) - i128::from(frame.metadata.source_time.as_nanos());
        let lead =
            i128::from(tracking.target_display_time_pc.as_nanos()) - i128::from(now.as_nanos());
        let budget = lead
            - i128::from(tracking.mapping_uncertainty.as_nanos())
            - i128::from(reserve_ms) * 1_000_000;
        let (Ok(age), Ok(lead), Ok(budget)) = (
            i64::try_from(age),
            i64::try_from(lead),
            i64::try_from(budget),
        ) else {
            return;
        };
        self.source_age.observe(age);
        self.target_lead.observe(lead);
        self.conservative_budget.observe(budget);
    }

    pub(crate) fn finish(&self, report: &mut LiveVideoReport) {
        report.source_age_at_admission = self.source_age.summary();
        report.target_lead_at_admission = self.target_lead.summary();
        report.conservative_budget_at_admission = self.conservative_budget.summary();
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum AdmissionError {
    Invalid,
    SourceChanged,
    Late,
}

/// Live Wi-Fi PCVR admission policy tolerating normal LAN clock-sync jitter
/// (~2-3 ms on Wi-Fi vs the strict 2 ms calibration-anchor gate) and ~90 ms
/// end-to-end streaming display horizons (`PCVR_DISPLAY_HORIZON_EXTENSION_NS = 70 ms`).
pub(crate) fn live_pcvr_policy() -> CalibrationPolicy {
    CalibrationPolicy {
        max_sample_age: DurationNs::new(250_000_000),
        max_mapping_uncertainty: DurationNs::new(15_000_000),
        max_future_observation: DurationNs::new(5_000_000),
        max_display_skew: DurationNs::new(200_000_000),
        max_anchor_skew: DurationNs::new(200_000_000),
    }
}

/// Validates a rendered-pose-bound live encoded frame with the default
/// calibration-grade admission policy.
/// The deadline is derived from the rendered sample only. A newer network
/// sample is used solely to reject obsolete session/reference generations.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn admit(
    frame: &LiveEncodedFrame,
    session: SessionId,
    generation: Option<u32>,
    expected_config_revision: u32,
    last_frame: Option<FrameId>,
    now: TimestampNs,
    reserve_ms: u64,
) -> Result<TimestampNs, AdmissionError> {
    admit_with_policy(
        frame,
        session,
        generation,
        expected_config_revision,
        last_frame,
        now,
        reserve_ms,
        CalibrationPolicy::default(),
    )
}

fn check_tracking_deadline(
    tracking: RuntimeTracking,
    source_time: TimestampNs,
    now: TimestampNs,
    reserve_ms: u64,
    policy: CalibrationPolicy,
) -> Result<TimestampNs, AdmissionError> {
    if source_time.domain() != ClockDomain::Pc {
        return Err(AdmissionError::Invalid);
    }
    if policy.check_source_anchor(tracking, now).is_err()
        || now
            .checked_duration_since(source_time)
            .map_or(true, |age| age.as_nanos() > 50_000_000)
    {
        return Err(AdmissionError::Late);
    }
    let deadline = tracking
        .target_display_time_pc
        .as_nanos()
        .checked_sub(tracking.mapping_uncertainty.as_nanos())
        .and_then(|value| value.checked_sub(reserve_ms.saturating_mul(1_000_000)))
        .ok_or(AdmissionError::Late)?;
    if now.domain() != ClockDomain::Pc || deadline <= now.as_nanos() {
        return Err(AdmissionError::Late);
    }
    Ok(TimestampNs::new(ClockDomain::Pc, deadline))
}

/// Checks tracking freshness and remaining send budget before spending GPU encode time.
pub(crate) fn pre_encode_admit(
    tracking: RuntimeTracking,
    source_time: TimestampNs,
    now: TimestampNs,
    reserve_ms: u64,
    policy: CalibrationPolicy,
) -> Result<TimestampNs, AdmissionError> {
    check_tracking_deadline(tracking, source_time, now, reserve_ms, policy)
}

/// Validates a rendered-pose-bound live encoded frame against `policy` and an
/// explicit `reserve_ms` send lead before returning its PC transmission deadline.
#[allow(clippy::too_many_arguments)]
pub(crate) fn admit_with_policy(
    frame: &LiveEncodedFrame,
    session: SessionId,
    generation: Option<u32>,
    expected_config_revision: u32,
    last_frame: Option<FrameId>,
    now: TimestampNs,
    reserve_ms: u64,
    policy: CalibrationPolicy,
) -> Result<TimestampNs, AdmissionError> {
    admit_with_expected_codec(
        frame,
        session,
        generation,
        expected_config_revision,
        last_frame,
        now,
        reserve_ms,
        frame.codec,
        policy,
    )
}

/// Validates a rendered-pose-bound live encoded frame against `expected_codec`, `policy`,
/// and `reserve_ms` send lead before returning its PC transmission deadline.
#[allow(clippy::too_many_arguments)]
pub(crate) fn admit_with_expected_codec(
    frame: &LiveEncodedFrame,
    session: SessionId,
    generation: Option<u32>,
    expected_config_revision: u32,
    last_frame: Option<FrameId>,
    now: TimestampNs,
    reserve_ms: u64,
    expected_codec: VideoCodec,
    policy: CalibrationPolicy,
) -> Result<TimestampNs, AdmissionError> {
    let tracking = frame.render_tracking;
    let metadata = frame.metadata;
    if tracking.session_id != session
        || generation != Some(tracking.reference_space_generation().get())
    {
        return Err(AdmissionError::SourceChanged);
    }
    let is_keyframe = metadata.flags == FrameFlags::KEYFRAME.union(FrameFlags::REFERENCE_FRAME);
    let is_p_frame = metadata.flags == FrameFlags::REFERENCE_FRAME;
    if frame.codec != expected_codec
        || metadata.frame_id.get() == 0
        || last_frame.is_some_and(|id| metadata.frame_id <= id)
        || (is_p_frame && last_frame.is_none())
        || expected_config_revision == 0
        || metadata.config_revision != expected_config_revision
        || metadata.reference_space_generation != tracking.reference_space_generation().get()
        || metadata.render_pose != tracking.source.head.pose
        || metadata.render_pose_time != tracking.source.pose_time
        || metadata.target_display_time != tracking.source.target_display_time
        || metadata.source_time.domain() != ClockDomain::Pc
        || (!is_keyframe && !is_p_frame)
        || frame.bytes.is_empty()
        || frame.bytes.len() > MAX_LIVE_FRAME_BYTES
    {
        return Err(AdmissionError::Invalid);
    }
    let deadline =
        check_tracking_deadline(tracking, metadata.source_time, now, reserve_ms, policy)?;
    let units =
        snail_codec::parse_annex_b_access_units_for_codec::<1>(frame.codec, &frame.bytes)
            .map_err(|_| AdmissionError::Invalid)?;
    if units.len() != 1 || !valid_nal_set_for_codec(frame.codec, is_keyframe, &frame.bytes) {
        return Err(AdmissionError::Invalid);
    }
    Ok(deadline)
}

fn nal_type_mask(codec: VideoCodec, unit: &[u8]) -> u64 {
    let mut mask = 0u64;
    for window in unit.windows(4) {
        if window[..3] == [0, 0, 1] {
            let nal = match codec {
                VideoCodec::Avc => window[3] & 0x1F,
                VideoCodec::Hevc => (window[3] >> 1) & 0x3F,
            };
            mask |= 1u64 << nal;
        }
    }
    mask
}

fn valid_nal_set_for_codec(codec: VideoCodec, is_keyframe: bool, unit: &[u8]) -> bool {
    let mask = nal_type_mask(codec, unit);
    match codec {
        VideoCodec::Avc => {
            if is_keyframe {
                (mask & ((1 << 5) | (1 << 7) | (1 << 8))) == ((1 << 5) | (1 << 7) | (1 << 8))
                    && (mask & 0b11110) == 0
            } else {
                (mask & (1 << 1)) != 0
                    && (mask & ((1 << 5) | (1 << 7) | (1 << 8))) == 0
                    && (mask & 0b11100) == 0
            }
        }
        VideoCodec::Hevc => {
            const IRAP_MASK: u64 = 0b11_1111 << 16;
            const NON_IRAP_VCL_MASK: u64 = 0x3FF;
            const PARAM_SET_MASK: u64 = (1 << 32) | (1 << 33) | (1 << 34);
            if is_keyframe {
                (mask & PARAM_SET_MASK) == PARAM_SET_MASK
                    && (mask & ((1 << 19) | (1 << 20))) != 0
                    && (mask & NON_IRAP_VCL_MASK) == 0
            } else {
                (mask & (1 << 1)) != 0
                    && (mask & (IRAP_MASK | PARAM_SET_MASK)) == 0
                    && (mask & (NON_IRAP_VCL_MASK & !(1 << 1))) == 0
            }
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use snail_core::{
        DurationNs, Pose, PoseComponentState, PoseSample, PoseValidity, ReferenceSpaceGeneration,
        TrackingSnapshot,
    };

    fn motion_field(spatial_revision: u64) -> LiveMotionField {
        LiveMotionField {
            spatial_revision,
            frame_id: FrameId::new(2),
            prev_frame_id: FrameId::new(1),
            config_revision: 1,
            source_interval_ns: 11_000_000,
            eyes: 2,
            grid_w: 1,
            grid_h: 1,
            block_px: 16,
            quant: 2,
            flags: snail_protocol::MotionFieldFlags::HEAD_COMPENSATED,
            payload: vec![0x84],
            coarsened: 0,
        }
    }

    #[test]
    fn motion_slot_needs_ssw_on_a_negotiated_peer() {
        let mailbox = LiveVideoMailbox::default();
        assert!(mailbox.activate_spatial_revision(3));
        assert_eq!(mailbox.ssw_mode(), SswMode::Off);
        assert_eq!(mailbox.ssw_budget_kbps(), SSW_BUDGET_KBPS_DEFAULT);
        mailbox.set_ssw_peer(true);
        assert!(!mailbox.ssw_active(), "off by default");
        assert!(!mailbox.try_publish_motion(motion_field(3)));
        mailbox.set_ssw_mode(SswMode::Auto);
        assert!(mailbox.ssw_active());
        assert!(
            !mailbox.try_publish_motion(motion_field(2)),
            "stale revision"
        );
        assert!(mailbox.try_publish_motion(motion_field(3)));
        assert!(mailbox.try_publish_motion(motion_field(3)));
        assert_eq!(mailbox.ssw_mailbox_counts(), (2, 1));
        assert!(mailbox.try_take_motion().is_some());
        assert!(mailbox.try_take_motion().is_none());
        assert!(mailbox.try_publish_motion(motion_field(3)));
        mailbox.set_ssw_peer(false);
        assert!(!mailbox.ssw_active());
        assert!(mailbox.try_take_motion().is_none(), "session end drops it");
    }

    fn pc(ns: u64) -> TimestampNs {
        TimestampNs::new(ClockDomain::Pc, ns)
    }
    pub(crate) fn frame(id: u64) -> LiveEncodedFrame {
        let hs = |ns| TimestampNs::new(ClockDomain::Headset, ns);
        let tracking = RuntimeTracking {
            session_id: SessionId::new(7),
            sequence: 3,
            source: TrackingSnapshot {
                observed_time: hs(10_000_000),
                pose_time: hs(30_000_000),
                target_display_time: hs(30_000_000),
                reference_space_generation: ReferenceSpaceGeneration::INITIAL,
                head: PoseSample {
                    pose: Pose::IDENTITY,
                    predicted: true,
                    validity: PoseValidity {
                        position: PoseComponentState::Tracked,
                        orientation: PoseComponentState::Tracked,
                        linear_velocity_valid: false,
                        angular_velocity_valid: false,
                    },
                },
                controllers: [None, None],
            },
            received_at_pc: pc(1_000_000_000),
            observed_at_pc: pc(1_000_000_000),
            pose_time_pc: pc(1_020_000_000),
            target_display_time_pc: pc(1_020_000_000),
            mapping_revision: 1,
            mapping_uncertainty: DurationNs::new(1_000_000),
        };
        let fixture = include_bytes!("../../snail-quest/assets/m8_avc_baseline.h264");
        let units = snail_codec::parse_annex_b_access_units::<8>(fixture).unwrap();
        LiveEncodedFrame {
            spatial_revision: 1,
            codec: VideoCodec::Avc,
            metadata: FrameMetadata {
                frame_id: FrameId::new(id),
                config_revision: 1,
                source_time: pc(1_000_000_000),
                target_display_time: tracking.source.target_display_time,
                render_pose_time: tracking.source.pose_time,
                render_pose: tracking.source.head.pose,
                reference_space_generation: 1,
                flags: FrameFlags::KEYFRAME.union(FrameFlags::REFERENCE_FRAME),
            },
            render_tracking: tracking,
            bytes: units.bytes(fixture, 0).unwrap().to_vec(),
        }
    }

    #[test]
    fn admission_diagnostics_preserve_signed_budget_and_rendered_identity() {
        let value = frame(23);
        let original = value.metadata;
        let mut timings = LiveAdmissionTimings::default();
        timings.observe(&value, pc(1_015_000_000), 8);
        let mut report = LiveVideoReport::default();
        timings.finish(&mut report);
        assert_eq!(report.source_age_at_admission.unwrap().p50_ns, 15_000_000);
        assert_eq!(report.target_lead_at_admission.unwrap().p50_ns, 5_000_000);
        assert_eq!(
            report.conservative_budget_at_admission.unwrap().p50_ns,
            -4_000_000
        );
        assert_eq!(value.metadata, original);
        assert_eq!(
            admit(
                &value,
                SessionId::new(7),
                Some(1),
                1,
                None,
                pc(1_015_000_000),
                8
            ),
            Err(AdmissionError::Late)
        );
        let mut invalid = LiveAdmissionTimings::default();
        invalid.observe(
            &value,
            TimestampNs::new(ClockDomain::Headset, 1_015_000_000),
            8,
        );
        let mut report = LiveVideoReport::default();
        invalid.finish(&mut report);
        assert!(report.source_age_at_admission.is_none());
    }

    #[test]
    fn rendered_deadline_and_pose_are_not_retagged_from_newer_tracking() {
        let mut value = frame(23);
        assert_eq!(
            admit(
                &value,
                SessionId::new(7),
                Some(1),
                1,
                Some(FrameId::new(4)),
                pc(1_002_000_000),
                8
            ),
            Ok(pc(1_011_000_000))
        );
        assert_eq!(
            admit(
                &value,
                SessionId::new(7),
                Some(1),
                1,
                None,
                pc(1_011_000_000),
                8
            ),
            Err(AdmissionError::Late)
        );
        value.metadata.render_pose.position[0] = 1.0;
        assert_eq!(
            admit(
                &value,
                SessionId::new(7),
                Some(1),
                1,
                None,
                pc(1_002_000_000),
                8
            ),
            Err(AdmissionError::Invalid)
        );
    }

    #[test]
    fn admit_accepts_reconfigured_revision_and_rejects_stale_revision() {
        let mut value = frame(24);
        value.metadata.config_revision = 2;
        assert_eq!(
            admit(
                &value,
                SessionId::new(7),
                Some(1),
                1,
                None,
                pc(1_002_000_000),
                8
            ),
            Err(AdmissionError::Invalid)
        );
        assert_eq!(
            admit(
                &value,
                SessionId::new(7),
                Some(1),
                2,
                None,
                pc(1_002_000_000),
                8
            ),
            Ok(pc(1_011_000_000))
        );
    }

    #[test]
    fn stale_session_generation_ids_and_uncertainty_are_rejected() {
        let mut value = frame(2);
        for (session, generation, previous, expected) in [
            (8, Some(1), None, AdmissionError::SourceChanged),
            (7, Some(2), None, AdmissionError::SourceChanged),
            (7, None, None, AdmissionError::SourceChanged),
            (7, Some(1), Some(FrameId::new(2)), AdmissionError::Invalid),
        ] {
            assert_eq!(
                admit(
                    &value,
                    SessionId::new(session),
                    generation,
                    1,
                    previous,
                    pc(1_002_000_000),
                    8
                ),
                Err(expected)
            );
        }
        value.render_tracking.mapping_uncertainty = DurationNs::new(2_000_001);
        assert_eq!(
            admit(
                &value,
                SessionId::new(7),
                Some(1),
                1,
                None,
                pc(1_002_000_000),
                8
            ),
            Err(AdmissionError::Late)
        );
        value = frame(3);
        value.metadata.source_time = pc(1_003_000_000);
        assert_eq!(
            admit(
                &value,
                SessionId::new(7),
                Some(1),
                1,
                None,
                pc(1_002_000_000),
                8
            ),
            Err(AdmissionError::Late)
        );
        value = frame(3);
        value.bytes = vec![0, 0, 1, 9, 0xf0, 0, 0, 1, 1, 0x80];
        assert_eq!(
            admit(
                &value,
                SessionId::new(7),
                Some(1),
                1,
                None,
                pc(1_002_000_000),
                8
            ),
            Err(AdmissionError::Invalid)
        );
    }

    #[test]
    fn admit_with_live_pcvr_policy_allows_wifi_uncertainty_and_extended_horizon() {
        let mut value = frame(10);
        value.render_tracking.mapping_uncertainty = DurationNs::new(2_600_000);
        value.render_tracking.source.target_display_time = TimestampNs::new(
            ClockDomain::Headset,
            value.render_tracking.source.pose_time.as_nanos() + 45_000_000,
        );
        value.metadata.target_display_time = value.render_tracking.source.target_display_time;
        value.render_tracking.target_display_time_pc = TimestampNs::new(
            ClockDomain::Pc,
            value.render_tracking.pose_time_pc.as_nanos() + 45_000_000,
        );

        assert_eq!(
            admit(
                &value,
                SessionId::new(7),
                Some(1),
                1,
                None,
                pc(1_015_000_000),
                8
            ),
            Err(AdmissionError::Late)
        );
        assert_eq!(
            admit_with_policy(
                &value,
                SessionId::new(7),
                Some(1),
                1,
                None,
                pc(1_015_000_000),
                8,
                live_pcvr_policy(),
            ),
            Ok(pc(1_054_400_000))
        );

        // With 70 ms PCVR display horizon extension (+20 ms base = 90 ms ahead of observed_at),
        // a 45 ms game+encode elapsed interval still admits cleanly with 10 ms send reserve.
        value.render_tracking.source.target_display_time = TimestampNs::new(
            ClockDomain::Headset,
            value.render_tracking.source.pose_time.as_nanos() + 70_000_000,
        );
        value.metadata.target_display_time = value.render_tracking.source.target_display_time;
        value.render_tracking.target_display_time_pc = TimestampNs::new(
            ClockDomain::Pc,
            value.render_tracking.pose_time_pc.as_nanos() + 70_000_000,
        );
        value.metadata.source_time = pc(1_035_000_000);
        assert_eq!(
            admit_with_policy(
                &value,
                SessionId::new(7),
                Some(1),
                1,
                None,
                pc(1_045_000_000),
                10,
                live_pcvr_policy(),
            ),
            Ok(pc(1_077_400_000))
        );
    }

    #[test]
    fn mailbox_has_one_latest_slot_and_revocation_survives_contention() {
        let mailbox = LiveVideoMailbox::default();
        assert!(mailbox.activate_spatial_revision(1));
        assert!(mailbox.try_publish(frame(1)));
        assert!(mailbox.try_publish(frame(4)));
        assert_eq!(mailbox.try_take().unwrap().metadata.frame_id.get(), 4);
        assert!(mailbox.try_take().is_none());
        assert_eq!(mailbox.report().replaced, 1);
        assert!(mailbox.try_publish(frame(5)));
        let guard = mailbox.0.latest.lock().unwrap();
        assert!(!mailbox.try_publish(frame(6)));
        mailbox.stop();
        drop(guard);
        assert!(mailbox.try_take().is_none());
        assert!(!mailbox.try_publish(frame(7)));
        assert_eq!(mailbox.report().busy_drops, 1);
    }

    #[test]
    fn alignment_revocation_rejects_in_flight_output_and_old_reactivation() {
        let mailbox = LiveVideoMailbox::default();
        assert!(!mailbox.try_publish(frame(1)));
        assert!(mailbox.activate_spatial_revision(1));
        assert!(mailbox.try_publish(frame(2)));
        mailbox.revoke_spatial_revision();
        assert!(mailbox.try_take().is_none());
        assert!(!mailbox.try_publish(frame(3)));
        assert!(!mailbox.activate_spatial_revision(1));
        assert!(mailbox.activate_spatial_revision(2));
        assert!(!mailbox.try_publish(frame(4)));
        let mut current = frame(5);
        current.spatial_revision = 2;
        assert!(mailbox.try_publish(current));
        assert_eq!(mailbox.try_take().unwrap().spatial_revision, 2);
    }

    #[test]
    fn p_frame_admission_requires_prior_frame_and_validates_nal_set() {
        let mut p_frame = frame(2);
        p_frame.metadata.flags = FrameFlags::REFERENCE_FRAME;
        // AUD (9) + non-IDR P-slice (1)
        p_frame.bytes = vec![0, 0, 0, 1, 0x09, 0xf0, 0, 0, 0, 1, 0x41, 0x9a];

        assert_eq!(
            admit(
                &p_frame,
                SessionId::new(7),
                Some(1),
                1,
                None,
                pc(1_002_000_000),
                4
            ),
            Err(AdmissionError::Invalid)
        );
        assert_eq!(
            admit(
                &p_frame,
                SessionId::new(7),
                Some(1),
                1,
                Some(FrameId::new(1)),
                pc(1_002_000_000),
                4
            ),
            Ok(pc(1_015_000_000))
        );

        let mut bad_p = frame(3);
        bad_p.metadata.flags = FrameFlags::REFERENCE_FRAME;
        // Unexpected SPS (7) + IDR (5) inside a P-frame
        assert_eq!(
            admit(
                &bad_p,
                SessionId::new(7),
                Some(1),
                1,
                Some(FrameId::new(2)),
                pc(1_002_000_000),
                4
            ),
            Err(AdmissionError::Invalid)
        );
    }

    #[test]
    fn pre_encode_admit_checks_deadline_before_gpu_work() {
        let value = frame(1);
        assert_eq!(
            pre_encode_admit(
                value.render_tracking,
                value.metadata.source_time,
                pc(1_002_000_000),
                4,
                CalibrationPolicy::default(),
            ),
            Ok(pc(1_015_000_000))
        );
        assert_eq!(
            pre_encode_admit(
                value.render_tracking,
                value.metadata.source_time,
                pc(1_015_000_000),
                4,
                CalibrationPolicy::default(),
            ),
            Err(AdmissionError::Late)
        );
    }

    #[test]
    fn mailbox_wait_for_publish_wakes_and_p_overwrite_requests_idr() {
        let mailbox = LiveVideoMailbox::default();
        assert!(mailbox.activate_spatial_revision(1));
        assert!(mailbox.try_publish(frame(1)));

        let mut p_frame = frame(2);
        p_frame.metadata.flags = FrameFlags::REFERENCE_FRAME;
        p_frame.bytes = vec![0, 0, 0, 1, 0x09, 0xf0, 0, 0, 0, 1, 0x41, 0x9a];
        assert!(mailbox.try_publish(p_frame));
        assert!(mailbox.take_idr_request());
        assert!(!mailbox.take_idr_request());

        // Drain the latest item, then wake waiter from background publish thread.
        assert_eq!(mailbox.try_take().unwrap().metadata.frame_id.get(), 2);
        let producer = mailbox.clone();
        let handle = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(5));
            assert!(producer.try_publish(frame(3)));
        });
        let taken = mailbox
            .wait_for_publish(Duration::from_millis(250))
            .expect("wait_for_publish should wake immediately when frame is published");
        assert_eq!(taken.metadata.frame_id.get(), 3);
        handle.join().unwrap();
    }

    #[test]
    fn hevc_admission_validates_idr_vps_sps_pps_and_p_slices() {
        let mut idr = frame(1);
        idr.codec = VideoCodec::Hevc;
        idr.bytes = vec![
            0, 0, 0, 1, 0x46, 0x01, 0x50, // AUD (35)
            0, 0, 0, 1, 0x40, 0x01, 0x0C, // VPS (32)
            0, 0, 0, 1, 0x42, 0x01, 0x01, // SPS (33)
            0, 0, 0, 1, 0x44, 0x01, 0xC1, // PPS (34)
            0, 0, 0, 1, 0x26, 0x01, 0xAF, // IDR_W_RADL (19)
        ];
        assert!(admit_with_expected_codec(
            &idr,
            SessionId::new(7),
            Some(1),
            1,
            None,
            pc(1_002_000_000),
            4,
            VideoCodec::Hevc,
            CalibrationPolicy::default(),
        )
        .is_ok());

        // Codec mismatch must be rejected even for valid HEVC bytes.
        assert_eq!(
            admit_with_expected_codec(
                &idr,
                SessionId::new(7),
                Some(1),
                1,
                None,
                pc(1_002_000_000),
                4,
                VideoCodec::Avc,
                CalibrationPolicy::default(),
            ),
            Err(AdmissionError::Invalid)
        );

        let mut p = frame(2);
        p.codec = VideoCodec::Hevc;
        p.metadata.flags = FrameFlags::REFERENCE_FRAME;
        p.bytes = vec![
            0, 0, 0, 1, 0x46, 0x01, 0x50, // AUD (35)
            0, 0, 0, 1, 0x02, 0x01, 0xD0, // TRAIL_R (1)
        ];
        assert!(admit_with_expected_codec(
            &p,
            SessionId::new(7),
            Some(1),
            1,
            Some(FrameId::new(1)),
            pc(1_002_000_000),
            4,
            VideoCodec::Hevc,
            CalibrationPolicy::default(),
        )
        .is_ok());
    }

    #[test]
    fn busy_drop_of_p_frame_requests_idr_immediately() {
        let mailbox = LiveVideoMailbox::default();
        assert!(mailbox.activate_spatial_revision(1));
        let _guard = mailbox.0.latest.lock().unwrap();
        let _ = mailbox.take_idr_request();
        let mut p_frame = frame(2);
        p_frame.metadata.flags = FrameFlags::REFERENCE_FRAME;
        assert!(!mailbox.try_publish(p_frame));
        assert!(mailbox.take_idr_request());
        // Dropping a keyframe on contention does not need an extra IDR request.
        assert!(!mailbox.try_publish(frame(3)));
        assert!(!mailbox.take_idr_request());
    }
}
