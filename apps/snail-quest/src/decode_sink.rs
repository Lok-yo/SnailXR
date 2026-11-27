//! M8-5 finite AVC decoder sink with bounded metadata and native-image handoff.

use crate::video::CompleteVideoFrame;
use snail_codec::{AccessUnitDependency, AccessUnitMetadata, VideoCodec};
use snail_core::{ClockDomain, TimestampNs};
use snail_protocol::FrameFlags;

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct SinkReport {
    pub submitted: u64,
    pub decoded: u64,
    pub late_inputs: u64,
    pub late_keyframes_decoded: u64,
    pub late_keyframes_not_presented: u64,
    pub broken_chain_drops: u64,
    pub invalid_inputs: u64,
    pub pressure_drops: u64,
    pub keyframe_pressure_flushes: u64,
    pub watchdog_flushes: u64,
    pub recovery_requests: u64,
    pub format_changes: u64,
    pub geometry_reconfigs: u64,
    pub flushes: u64,
    pub invalidated_pending: u64,
    pub last_decoded_frame_id: Option<u64>,
    pub native_images_acquired: u64,
    pub native_images_returned: u64,
    pub native_stale_images: u64,
    pub native_pending_invalidated: u64,
    pub native_acquire_fences: u64,
    pub peak_native_images_retained: usize,
    pub native_tokens_published: u64,
    pub native_gpu_returns: u64,
    pub late_outputs: u64,
    pub late_native_images: u64,
    pub maximum_admission_to_output_ns: u64,
    pub maximum_admission_to_native_ns: u64,
    pub final_snapshot: snail_codec::DecoderSnapshot,
    pub terminal_error: Option<String>,
}

/// Watchdog stall threshold for in-flight `pending` / `native_pending` entries
/// that stop producing decoded output (250 ms).
const WATCHDOG_STALL_NS: u64 = 250_000_000;

#[derive(Clone, Copy, Debug)]
struct PendingFrame {
    metadata: snail_protocol::FrameMetadata,
    admitted_at: TimestampNs,
    #[cfg_attr(not(target_os = "android"), allow(dead_code))]
    present: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[cfg_attr(not(any(test, target_os = "android")), allow(dead_code))]
enum InputDecision {
    Admit { present: bool },
    FlushAndAdmitKeyframe { present: bool },
    DropAwaitingKeyframe,
    BreakChainLate,
    BreakChainGap,
    BreakChainPressure,
}

/// Pure host-testable decoder recovery state machine for FX-2:
/// - Tracks whether the DPB reference chain is intact (`awaiting_keyframe`, `last_submitted_frame_id`).
/// - Never drops keyframes on deadline or pending-slot pressure.
/// - Detects dependent-frame drops/gaps and triggers a clean IDR recovery request.
/// - Trips a 250 ms watchdog if in-flight entries produce no decoder output.
#[derive(Clone, Debug)]
#[cfg_attr(not(any(test, target_os = "android")), allow(dead_code))]
struct ChainRecoveryState {
    awaiting_keyframe: bool,
    last_submitted_frame_id: Option<u64>,
    has_presented_in_generation: bool,
    stall_since: Option<TimestampNs>,
}

#[cfg_attr(not(any(test, target_os = "android")), allow(dead_code))]
impl ChainRecoveryState {
    const fn new() -> Self {
        Self {
            awaiting_keyframe: true,
            last_submitted_frame_id: None,
            has_presented_in_generation: false,
            stall_since: None,
        }
    }

    fn on_generation_reset(&mut self) {
        self.awaiting_keyframe = true;
        self.last_submitted_frame_id = None;
        self.has_presented_in_generation = false;
        self.stall_since = None;
    }

    fn on_flush(&mut self) {
        self.awaiting_keyframe = true;
        self.last_submitted_frame_id = None;
        self.stall_since = None;
    }

    fn mark_chain_broken(&mut self) {
        self.awaiting_keyframe = true;
        self.last_submitted_frame_id = None;
    }

    fn on_output_progress(&mut self, now: TimestampNs, still_in_flight: bool, presented: bool) {
        if presented {
            self.has_presented_in_generation = true;
        }
        self.stall_since = still_in_flight.then_some(now);
    }

    fn on_submitted(&mut self, frame_id: u64, is_keyframe: bool, now: TimestampNs) {
        if is_keyframe {
            self.awaiting_keyframe = false;
        }
        self.last_submitted_frame_id = Some(frame_id);
        if self.stall_since.is_none() {
            self.stall_since = Some(now);
        }
    }

    fn classify_input(
        &mut self,
        metadata: snail_protocol::FrameMetadata,
        now: TimestampNs,
        in_flight: usize,
        capacity: usize,
    ) -> InputDecision {
        let is_keyframe = metadata.flags.contains(FrameFlags::KEYFRAME);
        let is_late = now.domain() == ClockDomain::Headset
            && metadata.target_display_time.domain() == ClockDomain::Headset
            && now >= metadata.target_display_time;
        if is_keyframe {
            // Decode keyframes unconditionally so the DPB always recovers;
            // skip presentation if late unless no frame has been shown yet in
            // this stream generation (e.g. static desktop after codec reconfig).
            let present = !is_late || !self.has_presented_in_generation;
            if in_flight >= capacity {
                InputDecision::FlushAndAdmitKeyframe { present }
            } else {
                InputDecision::Admit { present }
            }
        } else if self.awaiting_keyframe {
            InputDecision::DropAwaitingKeyframe
        } else if self
            .last_submitted_frame_id
            .is_some_and(|prev| metadata.frame_id.get() != prev.saturating_add(1))
        {
            self.mark_chain_broken();
            InputDecision::BreakChainGap
        } else if is_late {
            self.mark_chain_broken();
            InputDecision::BreakChainLate
        } else if in_flight >= capacity {
            self.mark_chain_broken();
            InputDecision::BreakChainPressure
        } else {
            InputDecision::Admit { present: true }
        }
    }

    fn check_watchdog(&mut self, now: TimestampNs, in_flight: bool) -> bool {
        if !in_flight {
            self.stall_since = None;
            return false;
        }
        if now.domain() != ClockDomain::Headset {
            return false;
        }
        match self.stall_since {
            None => {
                self.stall_since = Some(now);
                false
            }
            Some(since) => {
                if now.as_nanos().saturating_sub(since.as_nanos()) >= WATCHDOG_STALL_NS {
                    self.on_flush();
                    true
                } else {
                    false
                }
            }
        }
    }
}

/// Fixed metadata-only correlation; native handles never enter this host model.
#[derive(Default)]
struct NativeCorrelations {
    slots: [Option<(u64, i64, PendingFrame)>; 4],
}
impl NativeCorrelations {
    fn len(&self) -> usize {
        self.slots.iter().filter(|s| s.is_some()).count()
    }
    fn insert(
        &mut self,
        generation: u64,
        pts: i64,
        frame: PendingFrame,
    ) -> Result<(), &'static str> {
        if pts <= 0 || self.slots.iter().flatten().any(|s| s.1 == pts) {
            return Err("invalid or duplicate native PTS");
        }
        let slot = self
            .slots
            .iter_mut()
            .find(|s| s.is_none())
            .ok_or("native correlation capacity exhausted")?;
        *slot = Some((generation, pts, frame));
        Ok(())
    }
    fn take(&mut self, generation: u64, pts: i64) -> Option<PendingFrame> {
        let slot = self
            .slots
            .iter_mut()
            .find(|s| s.is_some_and(|s| s.0 == generation && s.1 == pts))?;
        slot.take().map(|s| s.2)
    }
    fn clear(&mut self) -> usize {
        let count = self.len();
        self.slots.fill(None);
        count
    }
}

fn completion_timing(frame: PendingFrame, now: TimestampNs) -> Option<(u64, bool)> {
    if now.domain() != ClockDomain::Headset || frame.admitted_at.domain() != ClockDomain::Headset {
        return None;
    }
    Some((
        now.as_nanos().checked_sub(frame.admitted_at.as_nanos())?,
        now >= frame.metadata.target_display_time,
    ))
}

#[cfg_attr(not(test), allow(dead_code))]
fn input_metadata(frame: &CompleteVideoFrame, now: TimestampNs) -> Option<AccessUnitMetadata> {
    input_metadata_with_limit(frame, now, VideoCodec::Avc, 64 * 1024)
}

#[cfg_attr(not(test), allow(dead_code))]
fn input_metadata_with_limit(
    frame: &CompleteVideoFrame,
    now: TimestampNs,
    codec: VideoCodec,
    max_input_bytes: usize,
) -> Option<AccessUnitMetadata> {
    input_metadata_with_policy(frame, now, codec, max_input_bytes, false)
}

fn input_metadata_with_policy(
    frame: &CompleteVideoFrame,
    now: TimestampNs,
    codec: VideoCodec,
    max_input_bytes: usize,
    allow_late_keyframe: bool,
) -> Option<AccessUnitMetadata> {
    let m = frame.metadata;
    let is_keyframe = m.flags.contains(FrameFlags::KEYFRAME);
    if now.domain() != ClockDomain::Headset
        || m.source_time.domain() != ClockDomain::Pc
        || m.target_display_time.domain() != ClockDomain::Headset
        || (now >= m.target_display_time && !(allow_late_keyframe && is_keyframe))
        || frame.bytes.is_empty()
        || frame.bytes.len() > max_input_bytes
    {
        return None;
    }
    let units = snail_codec::parse_annex_b_access_units_for_codec::<1>(codec, &frame.bytes).ok()?;
    if units.len() != 1 {
        return None;
    }
    let mut nal_types = 0u64;
    for w in frame.bytes.windows(4) {
        if w[..3] == [0, 0, 1] {
            let nal = match codec {
                VideoCodec::Avc => w[3] & 31,
                VideoCodec::Hevc => (w[3] >> 1) & 63,
            };
            nal_types |= 1u64 << nal;
        }
    }
    let dependency = match codec {
        VideoCodec::Avc => {
            if m.flags.contains(FrameFlags::KEYFRAME)
                && nal_types & ((1 << 5) | (1 << 7) | (1 << 8)) == ((1 << 5) | (1 << 7) | (1 << 8))
                && nal_types & 0b11110 == 0
            {
                AccessUnitDependency::Independent
            } else if !m.flags.contains(FrameFlags::KEYFRAME)
                && m.flags.contains(FrameFlags::REFERENCE_FRAME)
                && nal_types & (1 << 1) != 0
                && nal_types & ((1 << 5) | (1 << 7) | (1 << 8)) == 0
                && nal_types & 0b11100 == 0
            {
                AccessUnitDependency::Reference
            } else {
                return None;
            }
        }
        VideoCodec::Hevc => {
            const IRAP_MASK: u64 = 0b11_1111 << 16;
            const NON_IRAP_VCL_MASK: u64 = 0x3FF;
            const PARAM_SET_MASK: u64 = (1 << 32) | (1 << 33) | (1 << 34);
            if m.flags.contains(FrameFlags::KEYFRAME)
                && (nal_types & PARAM_SET_MASK) == PARAM_SET_MASK
                && (nal_types & ((1 << 19) | (1 << 20))) != 0
                && (nal_types & NON_IRAP_VCL_MASK) == 0
            {
                AccessUnitDependency::Independent
            } else if !m.flags.contains(FrameFlags::KEYFRAME)
                && m.flags.contains(FrameFlags::REFERENCE_FRAME)
                && (nal_types & (1 << 1)) != 0
                && (nal_types & (IRAP_MASK | PARAM_SET_MASK)) == 0
                && (nal_types & (NON_IRAP_VCL_MASK & !(1 << 1))) == 0
            {
                AccessUnitDependency::Reference
            } else {
                return None;
            }
        }
    };
    Some(AccessUnitMetadata {
        frame_id: m.frame_id,
        source_time: m.source_time,
        target_display_time: m.target_display_time,
        dependency,
    })
}

#[cfg(target_os = "android")]
mod android {
    use super::*;
    use crate::{android_decoder::AndroidVideoDecoder, network::VideoHandoff};
    use snail_codec::{
        DecoderConfiguration, DecoderEvent, InputAdmission, OutputDisposition, VideoCodec,
        VideoDecoderBackend,
    };
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    };
    use std::thread::{self, JoinHandle};
    use std::time::Duration;

    pub(crate) struct SinkHandle {
        native_handoff: crate::native_handoff::Handoff,
        video_handoff: VideoHandoff,
        stop: Arc<AtomicBool>,
        report: mpsc::Receiver<SinkReport>,
        join: Option<JoinHandle<()>>,
    }
    impl SinkHandle {
        pub(crate) fn native_handoff(&self) -> crate::native_handoff::Handoff {
            self.native_handoff.clone()
        }
        pub(crate) fn request_stop(&self) {
            self.stop.store(true, Ordering::Release);
            self.video_handoff.notify_waiters();
        }
        pub(crate) fn shutdown(mut self, timeout: Duration) -> Result<SinkReport, String> {
            self.request_stop();
            let report = self
                .report
                .recv_timeout(timeout)
                .map_err(|e| e.to_string())?;
            if let Some(join) = self.join.take() {
                join.join()
                    .map_err(|_| "decoder thread panicked".to_owned())?;
            }
            Ok(report)
        }
    }
    impl Drop for SinkHandle {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Release);
            self.video_handoff.notify_waiters();
        }
    }

    pub(crate) fn spawn(
        handoff: VideoHandoff,
        tracking: crate::network::TrackingHandoff,
        native: bool,
        stereo: bool,
    ) -> Result<SinkHandle, String> {
        let stop = Arc::new(AtomicBool::new(false));
        let worker_stop = stop.clone();
        let (ready_tx, ready_rx) = mpsc::sync_channel(1);
        let (report_tx, report_rx) = mpsc::sync_channel(1);
        let (native_handoff, returns_tx, returns_rx) = crate::native_handoff::Handoff::new();
        let worker_native_handoff = native_handoff.clone();
        let handle_handoff = handoff.clone();
        let join = thread::Builder::new()
            .name("snailxr-avc-sink".to_owned())
            .spawn(move || {
                let mut decoder = AndroidVideoDecoder::new();
                let (width, height) = if stereo { (640, 360) } else { (320, 180) };
                let max_au_bytes = if native {
                    crate::video::MAX_PCVR_FRAME_BYTES
                } else {
                    64 * 1024
                };
                let config =
                    DecoderConfiguration::new(VideoCodec::Avc, width, height, max_au_bytes)
                        .expect("constant decoder configuration is valid");
                let configured = if native {
                    decoder.configure_native_output(config)
                } else {
                    decoder.configure(config).map_err(|e| e.to_string())
                };
                if let Err(error) = configured {
                    let _ = ready_tx.send(Err(error));
                    return;
                }
                if ready_tx.send(Ok(())).is_err() {
                    return;
                }
                let mut report = SinkReport::default();
                let result = run(
                    &mut decoder,
                    &handoff,
                    &worker_stop,
                    &mut report,
                    native,
                    &worker_native_handoff,
                    &returns_tx,
                    &returns_rx,
                    (width, height),
                );
                if let Err(error) = result {
                    report.terminal_error = Some(error);
                    tracking.request_stop();
                }
                if let Err(error) = decoder.stop() {
                    report.terminal_error = Some(error.to_string());
                }
                report.final_snapshot = decoder.snapshot();
                log::info!("M8 network AVC correctness sink report: {report:?}");
                let _ = report_tx.send(report);
            })
            .map_err(|e| e.to_string())?;
        let handle = SinkHandle {
            native_handoff,
            video_handoff: handle_handoff,
            stop,
            report: report_rx,
            join: Some(join),
        };
        ready_rx
            .recv_timeout(Duration::from_secs(3))
            .map_err(|e| e.to_string())??;
        log::info!(
            "M8 network AVC correctness sink configured; native={} stereo={} pending_capacity=4",
            native,
            stereo
        );
        Ok(handle)
    }

    #[allow(clippy::too_many_arguments)]
    fn run(
        decoder: &mut AndroidVideoDecoder,
        handoff: &VideoHandoff,
        stop: &AtomicBool,
        report: &mut SinkReport,
        native: bool,
        native_handoff: &crate::native_handoff::Handoff,
        returns_tx: &mpsc::SyncSender<crate::native_handoff::Returned>,
        returns_rx: &mpsc::Receiver<crate::native_handoff::Returned>,
        mut dimensions: (u32, u32),
    ) -> Result<(), String> {
        // Full protocol metadata is kept locally; codec metadata remains runtime neutral.
        let mut pending: [Option<PendingFrame>; 4] = [None; 4];
        let mut native_pending = NativeCorrelations::default();
        let mut last_rendered_pts = 0;
        let mut retired_pts = 0;
        let mut generation = handoff.decoder_generation().0;
        let mut flush_epoch = handoff.decoder_flush_epoch();
        let mut chain = ChainRecoveryState::new();
        let mut codec = VideoCodec::Avc;
        // Rc reader and AImage remain on this thread until unique tokens return.
        type Retained = [Option<(
            crate::native_handoff::Identity,
            crate::native_image_probe::PendingNativeImage,
        )>; crate::native_handoff::CAPACITY];
        let mut retained: Retained = std::array::from_fn(|_| None);
        let mut serial = 0u64;
        let drain_returns = |retained: &mut Retained, report: &mut SinkReport| {
            while let Ok(returned) = returns_rx.try_recv() {
                let identity = returned.identity;
                let slot = retained
                    .iter_mut()
                    .find(|s| s.as_ref().is_some_and(|s| s.0 == identity))
                    .expect("unique native return must match an owner slot");
                if let crate::native_handoff::ReturnDisposition::GpuComplete(fence) =
                    returned.disposition
                {
                    use std::os::fd::IntoRawFd;
                    slot.as_mut()
                        .expect("matched native image")
                        .1
                        .set_release_fence(fence.map_or(-1, |f| f.into_raw_fd()));
                    report.native_gpu_returns += 1;
                }
                // Unread preserves acquire dependency; GPU completion replaces it.
                drop(slot.take());
                report.native_images_returned += 1;
            }
        };
        let mut summary_at = std::time::Instant::now();
        let mut summary_prev = [0u64; 8];
        let result = (|| -> Result<(), String> {
            while !stop.load(Ordering::Acquire) {
                drain_returns(&mut retained, report);
                // One line per second, only when something recovery-related
                // happened: identifies what drives decoder flushes without
                // per-frame logcat writes.
                if summary_at.elapsed() >= Duration::from_secs(1) {
                    let now_counters = [
                        report.flushes,
                        report.watchdog_flushes,
                        report.keyframe_pressure_flushes,
                        report.late_inputs,
                        report.pressure_drops,
                        report.broken_chain_drops,
                        report.recovery_requests,
                        report.decoded,
                    ];
                    if now_counters[..7] != summary_prev[..7] {
                        let d = |i: usize| now_counters[i].saturating_sub(summary_prev[i]);
                        log::info!(
                            "M8 decode sink 1s: flushes={} (watchdog={} kf_pressure={}) late_inputs={} pressure_drops={} chain_drops={} recovery_req={} decoded={} in_flight={}",
                            d(0),
                            d(1),
                            d(2),
                            d(3),
                            d(4),
                            d(5),
                            d(6),
                            d(7),
                            pending.iter().filter(|m| m.is_some()).count() + native_pending.len()
                        );
                    }
                    summary_prev = now_counters;
                    summary_at = std::time::Instant::now();
                }
                if let Some((target_w, target_h)) = handoff.negotiated_geometry() {
                    let target_codec = handoff.negotiated_codec();
                    if (target_w, target_h) != dimensions || target_codec != codec {
                        native_handoff.invalidate();
                        drain_returns(&mut retained, report);
                        if retained.iter().any(Option::is_some) {
                            thread::sleep(Duration::from_millis(1));
                            continue;
                        }
                        report.invalidated_pending +=
                            pending.iter().filter(|m| m.is_some()).count() as u64;
                        pending.fill(None);
                        report.native_pending_invalidated += native_pending.clear() as u64;
                        retired_pts = last_rendered_pts;
                        decoder.stop().map_err(|e| e.to_string())?;
                        let max_au_bytes = if native {
                            crate::video::MAX_PCVR_FRAME_BYTES
                        } else {
                            64 * 1024
                        };
                        let config = DecoderConfiguration::new(
                            target_codec,
                            target_w,
                            target_h,
                            max_au_bytes,
                        )
                        .map_err(|e| e.to_string())?;
                        if native {
                            decoder.configure_native_output(config)?;
                        } else {
                            decoder.configure(config).map_err(|e| e.to_string())?;
                        }
                        dimensions = (target_w, target_h);
                        codec = target_codec;
                        generation = handoff.decoder_generation().0;
                        flush_epoch = handoff.decoder_flush_epoch();
                        chain.on_generation_reset();
                        report.geometry_reconfigs = report.geometry_reconfigs.saturating_add(1);
                        // If the first IDR of the reconfigured stream was missed while
                        // AMediaCodec was recreating (e.g. VR -> Desktop switch), ask
                        // the server for a fresh IDR immediately.
                        if !handoff.has_pending_keyframe() {
                            handoff.request_decoder_recovery();
                            report.recovery_requests = report.recovery_requests.saturating_add(1);
                        }
                        log::info!(
                            "M8 network video sink reconfigured to {:?} {}x{} (reconfig={})",
                            codec,
                            target_w,
                            target_h,
                            report.geometry_reconfigs
                        );
                    }
                }
                let (current, active) = handoff.decoder_generation();
                if !active || current != generation {
                    native_handoff.invalidate();
                    drain_returns(&mut retained, report);
                }
                if current != generation {
                    decoder.flush().map_err(|e| e.to_string())?;
                    report.flushes += 1;
                    report.invalidated_pending +=
                        pending.iter().filter(|m| m.is_some()).count() as u64;
                    pending.fill(None);
                    report.native_pending_invalidated += native_pending.clear() as u64;
                    retired_pts = last_rendered_pts;
                    generation = current;
                    flush_epoch = handoff.decoder_flush_epoch();
                    chain.on_generation_reset();
                } else {
                    let current_flush_epoch = handoff.decoder_flush_epoch();
                    if current_flush_epoch != flush_epoch {
                        decoder.flush().map_err(|e| e.to_string())?;
                        report.flushes += 1;
                        report.invalidated_pending +=
                            pending.iter().filter(|m| m.is_some()).count() as u64;
                        pending.fill(None);
                        report.native_pending_invalidated += native_pending.clear() as u64;
                        retired_pts = last_rendered_pts;
                        flush_epoch = current_flush_epoch;
                        chain.on_flush();
                    }
                }
                // The diagnostic never queues a second Surface render while
                // one image is awaiting acquisition: do not depend on an
                // undocumented BufferQueue depth to make release nonblocking.
                let output_budget = if native {
                    usize::from(native_pending.len() == 0 && retained.iter().any(Option::is_none))
                } else {
                    8
                };
                for _ in 0..output_budget {
                    match decoder.poll_output().map_err(|e| e.to_string())? {
                        DecoderEvent::TryAgain => break,
                        DecoderEvent::FormatChanged { width, height, .. } => {
                            if (width, height) != dimensions {
                                return Err("unexpected decoded dimensions".to_owned());
                            }
                            report.format_changes += 1;
                        }
                        DecoderEvent::OutputReady(output) => {
                            let pts = decoder
                                .output_timestamp_ns(output.lease)
                                .map_err(|e| e.to_string())?;
                            let present = pending
                                .iter()
                                .flatten()
                                .find(|m| m.metadata.frame_id == output.metadata.frame_id)
                                .is_none_or(|m| m.present);
                            // Return native codec ownership even if correlation validation fails.
                            decoder
                                .release_output(
                                    output.lease,
                                    if native && present {
                                        OutputDisposition::RenderNow
                                    } else {
                                        OutputDisposition::Discard
                                    },
                                )
                                .map_err(|e| e.to_string())?;
                            let slot = pending
                                .iter()
                                .position(|m| {
                                    m.is_some_and(|m| {
                                        m.metadata.frame_id == output.metadata.frame_id
                                    })
                                })
                                .ok_or_else(|| "missing network output correlation".to_owned())?;
                            let original = pending[slot]
                                .take()
                                .ok_or_else(|| "missing metadata".to_owned())?;
                            if original.metadata.source_time != output.metadata.source_time
                                || original.metadata.target_display_time
                                    != output.metadata.target_display_time
                            {
                                return Err("network output timing correlation changed".to_owned());
                            }
                            report.decoded += 1;
                            report.last_decoded_frame_id = Some(original.metadata.frame_id.get());
                            let now = snail_openxr_client::headset_monotonic_now()
                                .map_err(|e| e.to_string())?;
                            let (age, late) = completion_timing(original, now)
                                .ok_or_else(|| "invalid output clock".to_owned())?;
                            report.maximum_admission_to_output_ns =
                                report.maximum_admission_to_output_ns.max(age);
                            report.late_outputs += u64::from(late);
                            handoff.observe_quest_decode_ns(i64::try_from(age).unwrap_or(i64::MAX));
                            if !original.present {
                                report.late_keyframes_not_presented =
                                    report.late_keyframes_not_presented.saturating_add(1);
                            } else if native {
                                native_pending
                                    .insert(generation, pts, original)
                                    .map_err(str::to_owned)?;
                                last_rendered_pts = last_rendered_pts.max(pts);
                            }
                            let still_in_flight =
                                pending.iter().any(Option::is_some) || native_pending.len() > 0;
                            chain.on_output_progress(now, still_in_flight, original.present);
                            if crate::log_video_frame_sample(original.metadata.frame_id.get(), late)
                            {
                                log::info!(
                                    "M8 network AVC output: native={} generation={} revision={} frame_id={} pts_ns={} age_ns={} late={} present={}",
                                    native,
                                    generation,
                                    original.metadata.config_revision,
                                    original.metadata.frame_id.get(),
                                    pts,
                                    age,
                                    late,
                                    original.present
                                );
                            }
                        }
                        DecoderEvent::DrainComplete => {
                            return Err("unexpected live sink drain".to_owned());
                        }
                    }
                }
                if native {
                    for _ in 0..8 {
                        if retained.iter().all(Option::is_some) {
                            break;
                        }
                        let Some(image) = decoder.poll_native_image()? else {
                            break;
                        };
                        let properties = image.report();
                        report.native_images_acquired += 1;
                        report.peak_native_images_retained = report
                            .peak_native_images_retained
                            .max(1 + retained.iter().filter(|s| s.is_some()).count());
                        report.native_acquire_fences += u64::from(properties.acquire_fence_present);
                        let correlated =
                            native_pending.take(generation, properties.image_timestamp_ns);
                        let Some(frame) = correlated else {
                            drop(image);
                            report.native_images_returned += 1;
                            if properties.image_timestamp_ns <= retired_pts {
                                report.native_stale_images += 1;
                                continue;
                            }
                            return Err("uncorrelated native image timestamp".to_owned());
                        };
                        if (properties.image_width, properties.image_height)
                            != (dimensions.0 as i32, dimensions.1 as i32)
                        {
                            drop(image);
                            report.native_images_returned += 1;
                            return Err("unexpected native image dimensions".to_owned());
                        }
                        let now = snail_openxr_client::headset_monotonic_now()
                            .map_err(|e| e.to_string())?;
                        let (age, late) = completion_timing(frame, now)
                            .ok_or_else(|| "invalid native completion clock".to_owned())?;
                        report.maximum_admission_to_native_ns =
                            report.maximum_admission_to_native_ns.max(age);
                        report.late_native_images += u64::from(late);
                        let still_in_flight =
                            pending.iter().any(Option::is_some) || native_pending.len() > 0;
                        chain.on_output_progress(now, still_in_flight, true);
                        serial = serial
                            .checked_add(1)
                            .ok_or_else(|| "native token identity exhausted".to_owned())?;
                        let identity = crate::native_handoff::Identity {
                            generation,
                            serial,
                            frame_id: frame.metadata.frame_id.get(),
                        };
                        let acquire_fence =
                            image.duplicate_acquire_fence().map_err(|e| e.to_string())?;
                        let acquire_fence = if acquire_fence >= 0 {
                            use std::os::fd::FromRawFd;
                            // SAFETY: duplicate_acquire_fence transferred this
                            // newly duplicated descriptor to the caller.
                            Some(unsafe { std::os::fd::OwnedFd::from_raw_fd(acquire_fence) })
                        } else {
                            None
                        };
                        let buffer =
                            std::num::NonZeroUsize::new(image.hardware_buffer().as_ptr() as usize)
                                .ok_or_else(|| "native hardware buffer was null".to_owned())?;
                        // SAFETY: the matching image is installed in a retained
                        // owner slot before publication and remains until return.
                        let descriptor = unsafe {
                            crate::native_handoff::NativeDescriptor::new(
                                buffer,
                                u32::try_from(properties.image_width)
                                    .map_err(|_| "negative native width")?,
                                u32::try_from(properties.image_height)
                                    .map_err(|_| "negative native height")?,
                                properties.ahb_width,
                                properties.ahb_height,
                                properties.ahb_layers,
                                acquire_fence,
                            )
                        }
                        .map_err(str::to_owned)?;
                        let slot = retained
                            .iter_mut()
                            .find(|s| s.is_none())
                            .expect("native capacity checked before acquire");
                        *slot = Some((identity, image));
                        native_handoff.publish(
                            identity,
                            descriptor,
                            Some(frame.metadata),
                            returns_tx.clone(),
                        );
                        report.native_tokens_published += 1;
                        if crate::log_video_frame_sample(frame.metadata.frame_id.get(), late) {
                            log::info!(
                                "M8 network native image token published: generation={} revision={} frame_id={} pts_ns={} age_ns={} late={} properties={:?}",
                                generation,
                                frame.metadata.config_revision,
                                frame.metadata.frame_id.get(),
                                properties.image_timestamp_ns,
                                age,
                                late,
                                properties
                            );
                        }
                    }
                }
                let pending_count = pending.iter().filter(|m| m.is_some()).count();
                let in_flight_now = pending_count + native_pending.len() > 0;
                if in_flight_now {
                    let now =
                        snail_openxr_client::headset_monotonic_now().map_err(|e| e.to_string())?;
                    if chain.check_watchdog(now, true) {
                        log::warn!(
                            "FX-2 decode sink watchdog triggered after 250ms stall (pending={} native_pending={}); flushing decoder and requesting IDR",
                            pending_count,
                            native_pending.len()
                        );
                        native_handoff.invalidate();
                        drain_returns(&mut retained, report);
                        decoder.flush().map_err(|e| e.to_string())?;
                        report.flushes += 1;
                        report.watchdog_flushes = report.watchdog_flushes.saturating_add(1);
                        report.invalidated_pending += pending_count as u64;
                        pending.fill(None);
                        report.native_pending_invalidated += native_pending.clear() as u64;
                        retired_pts = last_rendered_pts;
                        handoff.request_decoder_recovery();
                        report.recovery_requests = report.recovery_requests.saturating_add(1);
                    }
                } else {
                    let _ = chain.check_watchdog(TimestampNs::new(ClockDomain::Headset, 0), false);
                }
                if active {
                    if let Some(frame) = handoff.try_take() {
                        if handoff.decoder_generation() != (generation, true) {
                            continue;
                        }
                        let now = snail_openxr_client::headset_monotonic_now()
                            .map_err(|e| e.to_string())?;
                        let is_keyframe = frame.metadata.flags.contains(FrameFlags::KEYFRAME);
                        let is_late = now >= frame.metadata.target_display_time;
                        let in_flight_count =
                            pending.iter().filter(|m| m.is_some()).count() + native_pending.len();
                        let decision =
                            chain.classify_input(frame.metadata, now, in_flight_count, 4);
                        let present = match decision {
                            InputDecision::DropAwaitingKeyframe => {
                                report.broken_chain_drops =
                                    report.broken_chain_drops.saturating_add(1);
                                continue;
                            }
                            InputDecision::BreakChainLate => {
                                report.late_inputs += 1;
                                handoff.request_decoder_recovery();
                                report.recovery_requests =
                                    report.recovery_requests.saturating_add(1);
                                continue;
                            }
                            InputDecision::BreakChainGap => {
                                report.broken_chain_drops =
                                    report.broken_chain_drops.saturating_add(1);
                                handoff.request_decoder_recovery();
                                report.recovery_requests =
                                    report.recovery_requests.saturating_add(1);
                                continue;
                            }
                            InputDecision::BreakChainPressure => {
                                report.pressure_drops += 1;
                                handoff.request_decoder_recovery();
                                report.recovery_requests =
                                    report.recovery_requests.saturating_add(1);
                                continue;
                            }
                            InputDecision::FlushAndAdmitKeyframe { present } => {
                                drain_returns(&mut retained, report);
                                decoder.flush().map_err(|e| e.to_string())?;
                                report.flushes += 1;
                                report.keyframe_pressure_flushes =
                                    report.keyframe_pressure_flushes.saturating_add(1);
                                report.invalidated_pending +=
                                    pending.iter().filter(|m| m.is_some()).count() as u64;
                                pending.fill(None);
                                report.native_pending_invalidated += native_pending.clear() as u64;
                                retired_pts = last_rendered_pts;
                                chain.on_flush();
                                present
                            }
                            InputDecision::Admit { present } => present,
                        };
                        let max_au_bytes = if native {
                            crate::video::MAX_PCVR_FRAME_BYTES
                        } else {
                            64 * 1024
                        };
                        let Some(metadata) =
                            input_metadata_with_policy(&frame, now, codec, max_au_bytes, true)
                        else {
                            report.invalid_inputs += 1;
                            // Even if this rejected AU was a keyframe, network.rs already
                            // cleared `awaiting_independent_frame` upon publishing it, so
                            // always request a fresh IDR to avoid stalling.
                            chain.mark_chain_broken();
                            handoff.request_decoder_recovery();
                            report.recovery_requests = report.recovery_requests.saturating_add(1);
                            continue;
                        };
                        let mut lease = match decoder.acquire_input().map_err(|e| e.to_string())? {
                            InputAdmission::Acquired(lease) => Some(lease),
                            _ if is_keyframe => {
                                drain_returns(&mut retained, report);
                                decoder.flush().map_err(|e| e.to_string())?;
                                report.flushes += 1;
                                report.keyframe_pressure_flushes =
                                    report.keyframe_pressure_flushes.saturating_add(1);
                                report.invalidated_pending +=
                                    pending.iter().filter(|m| m.is_some()).count() as u64;
                                pending.fill(None);
                                report.native_pending_invalidated += native_pending.clear() as u64;
                                retired_pts = last_rendered_pts;
                                chain.on_flush();
                                match decoder.acquire_input().map_err(|e| e.to_string())? {
                                    InputAdmission::Acquired(lease) => Some(lease),
                                    _ => None,
                                }
                            }
                            _ => None,
                        };
                        let Some(lease) = lease.take() else {
                            report.pressure_drops += 1;
                            chain.mark_chain_broken();
                            handoff.request_decoder_recovery();
                            report.recovery_requests = report.recovery_requests.saturating_add(1);
                            continue;
                        };
                        let Some(slot) = pending.iter().position(Option::is_none) else {
                            decoder.cancel_input(lease).map_err(|e| e.to_string())?;
                            report.pressure_drops += 1;
                            chain.mark_chain_broken();
                            handoff.request_decoder_recovery();
                            report.recovery_requests = report.recovery_requests.saturating_add(1);
                            continue;
                        };
                        let buffer = decoder.input_buffer(lease).map_err(|e| e.to_string())?;
                        if buffer.len() < frame.bytes.len() {
                            decoder.cancel_input(lease).map_err(|e| e.to_string())?;
                            report.invalid_inputs += 1;
                            chain.mark_chain_broken();
                            handoff.request_decoder_recovery();
                            report.recovery_requests = report.recovery_requests.saturating_add(1);
                            continue;
                        }
                        buffer[..frame.bytes.len()].copy_from_slice(&frame.bytes);
                        decoder
                            .submit_input(lease, frame.bytes.len(), metadata)
                            .map_err(|e| e.to_string())?;
                        if is_keyframe && is_late {
                            report.late_keyframes_decoded =
                                report.late_keyframes_decoded.saturating_add(1);
                        }
                        pending[slot] = Some(PendingFrame {
                            metadata: frame.metadata,
                            admitted_at: now,
                            present,
                        });
                        chain.on_submitted(frame.metadata.frame_id.get(), is_keyframe, now);
                        report.submitted += 1;
                    }
                }
                let in_flight_decode =
                    pending.iter().any(Option::is_some) || native_pending.len() > 0;
                let wait_window = if in_flight_decode {
                    Duration::from_micros(200)
                } else {
                    Duration::from_millis(2)
                };
                handoff.wait_for_publish(wait_window, stop);
            }
            Ok(())
        })();
        report.invalidated_pending += pending.iter().filter(|m| m.is_some()).count() as u64;
        report.native_pending_invalidated += native_pending.clear() as u64;
        // A caller timeout may detach us, but never permits destroying a reader
        // while a selected token is outstanding. Retire only on actual returns.
        while retained.iter().any(Option::is_some) {
            native_handoff.invalidate();
            drain_returns(&mut retained, report);
            if retained.iter().any(Option::is_some) {
                thread::sleep(Duration::from_millis(1));
            }
        }
        result
    }
}
#[cfg(target_os = "android")]
pub(crate) use android::{SinkHandle, spawn};

#[cfg(test)]
mod tests {
    use super::*;
    use snail_core::{FrameId, Pose};
    use snail_protocol::FrameMetadata;
    #[test]
    fn native_correlation_is_bounded_exact_and_generation_scoped() {
        let mut table = NativeCorrelations::default();
        let pending = PendingFrame {
            metadata: frame().metadata,
            admitted_at: TimestampNs::new(ClockDomain::Headset, 50),
            present: true,
        };
        for pts in 1..=4 {
            table.insert(7, pts, pending).unwrap();
        }
        assert_eq!(table.len(), 4);
        assert!(table.insert(7, 5, pending).is_err());
        assert!(table.insert(7, 1, pending).is_err());
        assert!(table.take(8, 1).is_none());
        assert!(table.take(7, 99).is_none());
        assert_eq!(table.take(7, 1).unwrap().metadata, pending.metadata);
        assert!(table.take(7, 1).is_none());
        assert_eq!(table.clear(), 3);
        assert_eq!(table.len(), 0);
        assert!(table.take(7, 2).is_none());
        assert!(table.insert(8, 0, pending).is_err());
        table.insert(8, 5, pending).unwrap();
    }
    #[test]
    fn native_pts_identity_is_not_frame_id_or_clock_time() {
        let mut table = NativeCorrelations::default();
        let pending = PendingFrame {
            metadata: frame().metadata,
            admitted_at: TimestampNs::new(ClockDomain::Headset, 50),
            present: true,
        };
        table.insert(1, 1000, pending).unwrap();
        assert!(
            table
                .take(1, pending.metadata.frame_id.get() as i64)
                .is_none()
        );
        let found = table.take(1, 1000).unwrap();
        assert_eq!(found.metadata.config_revision, 3);
        assert_eq!(found.metadata.source_time, pending.metadata.source_time);
        assert_eq!(found.metadata.render_pose, pending.metadata.render_pose);
    }
    #[test]
    fn completion_age_and_deadline_do_not_mix_clock_domains() {
        let pending = PendingFrame {
            metadata: frame().metadata,
            admitted_at: TimestampNs::new(ClockDomain::Headset, 50),
            present: true,
        };
        assert_eq!(
            completion_timing(pending, TimestampNs::new(ClockDomain::Headset, 99)),
            Some((49, false))
        );
        assert_eq!(
            completion_timing(pending, TimestampNs::new(ClockDomain::Headset, 100)),
            Some((50, true))
        );
        assert_eq!(
            completion_timing(pending, TimestampNs::new(ClockDomain::Headset, 49)),
            None
        );
        assert_eq!(
            completion_timing(pending, TimestampNs::new(ClockDomain::Pc, 100)),
            None
        );
    }
    fn frame() -> CompleteVideoFrame {
        CompleteVideoFrame {
            metadata: FrameMetadata {
                frame_id: FrameId::new(77),
                config_revision: 3,
                source_time: TimestampNs::new(ClockDomain::Pc, 8),
                target_display_time: TimestampNs::new(ClockDomain::Headset, 100),
                render_pose_time: TimestampNs::new(ClockDomain::Headset, 100),
                render_pose: Pose::IDENTITY,
                reference_space_generation: 1,
                flags: FrameFlags::KEYFRAME,
            },
            bytes: crate::avc_fixture::access_units()
                .unwrap()
                .bytes(crate::avc_fixture::BYTES, 0)
                .unwrap()
                .into(),
        }
    }
    #[test]
    fn replay_admission_keeps_original_identity_and_timing() {
        let table = crate::avc_fixture::access_units().unwrap();
        for index in 0..table.len() {
            let mut f = frame();
            f.bytes = table
                .bytes(crate::avc_fixture::BYTES, index)
                .unwrap()
                .into();
            let m = input_metadata(&f, TimestampNs::new(ClockDomain::Headset, 99)).unwrap();
            assert_eq!(m.frame_id, f.metadata.frame_id);
            assert_eq!(m.source_time, f.metadata.source_time);
            assert_eq!(m.target_display_time, f.metadata.target_display_time);
            assert_eq!(m.dependency, AccessUnitDependency::Independent);
        }
    }
    #[test]
    fn sink_rejects_late_wrong_clock_reference_and_oversized_input() {
        let mut f = frame();
        assert!(input_metadata(&f, TimestampNs::new(ClockDomain::Headset, 100)).is_none());
        assert!(input_metadata(&f, TimestampNs::new(ClockDomain::Pc, 1)).is_none());
        f.metadata.flags = FrameFlags::REFERENCE_FRAME;
        assert!(input_metadata(&f, TimestampNs::new(ClockDomain::Headset, 1)).is_none());
        f.metadata.flags = FrameFlags::KEYFRAME;
        f.bytes = vec![0; 65537].into_boxed_slice();
        assert!(input_metadata(&f, TimestampNs::new(ClockDomain::Headset, 1)).is_none());
        f.bytes = vec![0, 0, 1, 0x65].into_boxed_slice();
        assert!(input_metadata(&f, TimestampNs::new(ClockDomain::Headset, 1)).is_none());
        f = frame();
        let mut multiple = f.bytes.to_vec();
        multiple.extend_from_slice(&f.bytes);
        f.bytes = multiple.into_boxed_slice();
        assert!(input_metadata(&f, TimestampNs::new(ClockDomain::Headset, 1)).is_none());
    }

    #[test]
    fn dependent_fixture_requires_matching_idr_and_reference_nal_flags() {
        const BYTES: &[u8] = include_bytes!("../../snail-server/assets/m8_avc_dependent.h264");
        let table = snail_codec::parse_annex_b_access_units::<16>(BYTES).unwrap();
        assert_eq!(table.len(), 16);
        for index in 0..table.len() {
            let mut f = frame();
            f.bytes = table.bytes(BYTES, index).unwrap().into();
            let independent = index.is_multiple_of(8);
            f.metadata.flags = if independent {
                FrameFlags::KEYFRAME.union(FrameFlags::REFERENCE_FRAME)
            } else {
                FrameFlags::REFERENCE_FRAME
            };
            assert_eq!(
                input_metadata(&f, TimestampNs::new(ClockDomain::Headset, 1))
                    .unwrap()
                    .dependency,
                if independent {
                    AccessUnitDependency::Independent
                } else {
                    AccessUnitDependency::Reference
                }
            );
            f.metadata.flags = if independent {
                FrameFlags::REFERENCE_FRAME
            } else {
                FrameFlags::KEYFRAME.union(FrameFlags::REFERENCE_FRAME)
            };
            assert!(input_metadata(&f, TimestampNs::new(ClockDomain::Headset, 1)).is_none());
        }
    }

    #[test]
    fn hevc_keyframe_and_reference_nal_validation() {
        let mut idr = frame();
        idr.bytes = vec![
            0, 0, 0, 1, 0x46, 0x01, 0x50, // AUD (35)
            0, 0, 0, 1, 0x40, 0x01, 0x0C, // VPS (32)
            0, 0, 0, 1, 0x42, 0x01, 0x01, // SPS (33)
            0, 0, 0, 1, 0x44, 0x01, 0xC1, // PPS (34)
            0, 0, 0, 1, 0x26, 0x01, 0xAF, // IDR_W_RADL (19)
        ]
        .into_boxed_slice();
        idr.metadata.flags = FrameFlags::KEYFRAME.union(FrameFlags::REFERENCE_FRAME);
        assert_eq!(
            input_metadata_with_limit(
                &idr,
                TimestampNs::new(ClockDomain::Headset, 1),
                VideoCodec::Hevc,
                64 * 1024
            )
            .unwrap()
            .dependency,
            AccessUnitDependency::Independent
        );

        let mut p = frame();
        p.bytes = vec![
            0, 0, 0, 1, 0x46, 0x01, 0x50, // AUD (35)
            0, 0, 0, 1, 0x02, 0x01, 0xD0, // TRAIL_R (1)
        ]
        .into_boxed_slice();
        p.metadata.flags = FrameFlags::REFERENCE_FRAME;
        assert_eq!(
            input_metadata_with_limit(
                &p,
                TimestampNs::new(ClockDomain::Headset, 1),
                VideoCodec::Hevc,
                64 * 1024
            )
            .unwrap()
            .dependency,
            AccessUnitDependency::Reference
        );
        // Keyframe flag on P-frame NAL must be rejected.
        p.metadata.flags = FrameFlags::KEYFRAME;
        assert!(
            input_metadata_with_limit(
                &p,
                TimestampNs::new(ClockDomain::Headset, 1),
                VideoCodec::Hevc,
                64 * 1024
            )
            .is_none()
        );
    }

    #[test]
    fn fx2_late_keyframe_is_always_admitted_and_flushes_when_full() {
        let mut chain = ChainRecoveryState::new();
        let mut kf = frame();
        kf.metadata.frame_id = FrameId::new(10);
        kf.metadata.target_display_time = TimestampNs::new(ClockDomain::Headset, 100);
        kf.metadata.flags = FrameFlags::KEYFRAME;

        // First late keyframe after reset/reconfig is still presented so a
        // static desktop appears immediately even after codec recreation.
        let late_now = TimestampNs::new(ClockDomain::Headset, 150);
        assert!(
            input_metadata_with_policy(&kf, late_now, VideoCodec::Avc, 64 * 1024, true).is_some()
        );
        assert_eq!(
            chain.classify_input(kf.metadata, late_now, 0, 4),
            InputDecision::Admit { present: true }
        );
        chain.on_submitted(10, true, late_now);
        chain.on_output_progress(late_now, false, true);

        // Once a frame was presented, a later late keyframe decodes to rebuild
        // the DPB but skips presentation; when pending is full it flushes first.
        kf.metadata.frame_id = FrameId::new(20);
        assert_eq!(
            chain.classify_input(kf.metadata, late_now, 4, 4),
            InputDecision::FlushAndAdmitKeyframe { present: false }
        );

        // Generation reset (e.g. VR -> Desktop codec reconfig) clears presentation
        // history so the first late IDR of the new stream is presented again.
        chain.on_generation_reset();
        kf.metadata.frame_id = FrameId::new(21);
        assert_eq!(
            chain.classify_input(kf.metadata, late_now, 0, 4),
            InputDecision::Admit { present: true }
        );
    }

    #[test]
    fn fx2_dependent_drop_and_gap_break_chain_until_next_keyframe() {
        let mut chain = ChainRecoveryState::new();
        let mut meta = frame().metadata;
        meta.target_display_time = TimestampNs::new(ClockDomain::Headset, 200);

        // Before first keyframe, P-frames are silently dropped without feeding MediaCodec.
        meta.frame_id = FrameId::new(1);
        meta.flags = FrameFlags::REFERENCE_FRAME;
        assert_eq!(
            chain.classify_input(meta, TimestampNs::new(ClockDomain::Headset, 100), 0, 4),
            InputDecision::DropAwaitingKeyframe
        );

        // Admit keyframe 2 -> chain active.
        meta.frame_id = FrameId::new(2);
        meta.flags = FrameFlags::KEYFRAME;
        assert_eq!(
            chain.classify_input(meta, TimestampNs::new(ClockDomain::Headset, 100), 0, 4),
            InputDecision::Admit { present: true }
        );
        chain.on_submitted(2, true, TimestampNs::new(ClockDomain::Headset, 100));

        // Consecutive P-frame 3 admits cleanly.
        meta.frame_id = FrameId::new(3);
        meta.flags = FrameFlags::REFERENCE_FRAME;
        assert_eq!(
            chain.classify_input(meta, TimestampNs::new(ClockDomain::Headset, 110), 1, 4),
            InputDecision::Admit { present: true }
        );
        chain.on_submitted(3, false, TimestampNs::new(ClockDomain::Headset, 110));

        // Late P-frame 4 breaks chain and triggers recovery.
        meta.frame_id = FrameId::new(4);
        assert_eq!(
            chain.classify_input(meta, TimestampNs::new(ClockDomain::Headset, 200), 1, 4),
            InputDecision::BreakChainLate
        );
        // Subsequent P-frame 5 is dropped while awaiting keyframe.
        meta.frame_id = FrameId::new(5);
        assert_eq!(
            chain.classify_input(meta, TimestampNs::new(ClockDomain::Headset, 120), 1, 4),
            InputDecision::DropAwaitingKeyframe
        );

        // Keyframe 6 restores chain; jumping directly to P-frame 8 breaks chain on gap.
        meta.frame_id = FrameId::new(6);
        meta.flags = FrameFlags::KEYFRAME;
        assert_eq!(
            chain.classify_input(meta, TimestampNs::new(ClockDomain::Headset, 120), 1, 4),
            InputDecision::Admit { present: true }
        );
        chain.on_submitted(6, true, TimestampNs::new(ClockDomain::Headset, 120));

        meta.frame_id = FrameId::new(8);
        meta.flags = FrameFlags::REFERENCE_FRAME;
        assert_eq!(
            chain.classify_input(meta, TimestampNs::new(ClockDomain::Headset, 130), 1, 4),
            InputDecision::BreakChainGap
        );
    }

    #[test]
    fn fx2_watchdog_trips_after_250ms_without_output_and_resets_on_progress() {
        let mut chain = ChainRecoveryState::new();
        let t0 = TimestampNs::new(ClockDomain::Headset, 1_000_000_000);
        chain.on_submitted(1, true, t0);

        // Before 250 ms: no watchdog trip.
        assert!(!chain.check_watchdog(
            TimestampNs::new(ClockDomain::Headset, 1_000_000_000 + WATCHDOG_STALL_NS - 1),
            true
        ));
        // Progress resets stall timer while another frame stays in flight.
        let t1 = TimestampNs::new(ClockDomain::Headset, 1_200_000_000);
        chain.on_output_progress(t1, true, true);
        assert!(!chain.check_watchdog(
            TimestampNs::new(ClockDomain::Headset, 1_200_000_000 + WATCHDOG_STALL_NS - 1),
            true
        ));
        // Exactly 250 ms after last progress with in-flight work: watchdog trips and requires keyframe.
        assert!(chain.check_watchdog(
            TimestampNs::new(ClockDomain::Headset, 1_200_000_000 + WATCHDOG_STALL_NS),
            true
        ));
        assert!(chain.awaiting_keyframe);
        assert_eq!(chain.last_submitted_frame_id, None);
    }
}
